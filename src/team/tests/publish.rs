//! Publish lane (H5): host publish, unpublish, space copy, pin capture, add-device invite, Hub re-key.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine;
use sshub_sync_proto::team::{Approver, CredsMode, DomainId, HubRef, Preset, TeamId, TeamOp};

use crate::app::tests::MemoryPasswordStore;
use crate::profile::ProfilePaths;
use crate::store::{LauncherStore, ManagedHost, NewHost};
use crate::sync::crypto::{DeviceIdentity, DevicePublic};
use crate::sync::domain_gate::DomainKind;
use crate::sync::oplog::{HostFields, Op, OpBody};
use crate::team::bootstrap::ClaimString;
use crate::team::publish::{
    add_device_invite_local, append_hosts, capture_pin, capture_pin_with, derive_host_uid,
    publish_with, rekey_local, space_copy, unpublish, unpublish_by_name, PublishOpts, BATCH_CALLS,
};
use crate::team::{domain, invite, roster};
use crate::SshHost;

fn h8(parts: &[&[u8]]) -> [u8; 8] {
    let mut h = blake3::Hasher::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().as_bytes()[..8].try_into().unwrap()
}

struct Fx {
    _dir: tempfile::TempDir,
    paths: ProfilePaths,
    store: Arc<MemoryPasswordStore>,
    team: TeamId,
    share: DomainId,
    me: String,
    member: DomainId,
    relay: DevicePublic,
}

/// A real team on disk: the key of the team's device is written where `domain::identity` looks for
/// it, then the genesis goes through `roster::append` and the first space through `roster::space_create`.
fn fixture() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let paths = ProfilePaths {
        data_root: dir.path().to_path_buf(),
        id: "t".into(),
        name: "t".into(),
        root: dir.path().to_path_buf(),
        config_file: dir.path().join("config.toml"),
        ssh_config: dir.path().join("ssh_config"),
        compat: false,
    };
    let store = Arc::new(MemoryPasswordStore::default());
    let key = DeviceIdentity::generate();
    let pubk = key.public();
    let nonce = [7u8; 16];
    let team = DomainId(h8(&[b"sshub/team/id/v1", &pubk.ed25519_pub, &nonce]));
    let member = DomainId(h8(&[b"sshub/team/member/v1", &team.0, &pubk.ed25519_pub]));

    let tdir = domain::team_dir(&paths, &team);
    std::fs::create_dir_all(&tdir).unwrap();
    let pass = "test-pass".to_string();
    let key_file = tdir.join("device.key");
    std::fs::write(&key_file, key.to_encrypted(&pass)).unwrap();
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    crate::credentials::PasswordStore::set(&*store, &format!("team-key:{}", team.hex()), &pass)
        .unwrap();

    let id = domain::identity(&paths, &*store, &team).unwrap();
    assert_eq!(id.public(), pubk);
    let roster_store = domain::open(&paths, &team, &team, DomainKind::Roster).unwrap();
    let relay = DeviceIdentity::generate().public();
    roster::append(
        &roster_store,
        &id,
        OpBody::Team(TeamOp::TeamCreate {
            team,
            nonce,
            name: "t".into(),
            preset: Preset::Solo,
            k: 1,
            min_format: 1,
            owner: sshub_sync_proto::team::Dev {
                member,
                device: pubk.clone(),
                name: "owner".into(),
            },
            relay: relay.clone(),
            hub: HubRef {
                address: "hub.example:2222".into(),
                ssh_fp: [1u8; 32],
                generation: 1,
                prev: None,
            },
        }),
    )
    .unwrap();
    let share = roster::space_create(&paths, &*store, &team, "main", CredsMode::None).unwrap();
    Fx {
        _dir: dir,
        paths,
        store,
        team,
        share,
        me: pubk.device_id(),
        member,
        relay,
    }
}

fn personal_host(fx: &Fx, name: &str, address: &str) -> (LauncherStore, ManagedHost) {
    let personal = LauncherStore::open(fx.paths.launcher_db()).unwrap();
    let mut n = NewHost::launcher(name, address);
    n.port = Some(2200);
    n.username = Some("ops".into());
    let h = personal.create_host(&n).unwrap();
    (personal, h)
}

fn share_store(fx: &Fx, share: &DomainId) -> LauncherStore {
    let roster_store = domain::open(&fx.paths, &fx.team, &fx.team, DomainKind::Roster).unwrap();
    domain::open_share(&fx.paths, &fx.team, share, &roster_store).unwrap()
}

fn my_ops(fx: &Fx, st: &LauncherStore) -> Vec<Op> {
    st.sync_chain_tail(&fx.me, 0).unwrap()
}

fn no_scan(_: &SshHost) -> anyhow::Result<[u8; 32]> {
    anyhow::bail!("no scan in this test")
}

#[test]
fn publish_keeps_personal_copy_by_default() {
    let fx = fixture();
    let (personal, host) = personal_host(&fx, "web", "web.internal");
    let out = publish_with(
        &fx.paths,
        &*fx.store,
        &fx.team,
        &fx.share,
        &host,
        PublishOpts::default(),
        &no_scan,
    )
    .unwrap();
    assert_eq!(out.host, "web");
    assert_eq!(out.pin, None);
    // personal copy is still there
    assert_eq!(
        personal.get_host(host.id).unwrap().unwrap().address,
        "web.internal"
    );
    // and the share holds the host with its connection fields
    let shared = share_store(&fx, &fx.share).list_hosts().unwrap();
    let got = shared
        .iter()
        .find(|h| h.name == "web")
        .expect("host in the share");
    assert_eq!(got.address, "web.internal");
    assert_eq!(got.port, Some(2200));
    assert_eq!(got.username.as_deref(), Some("ops"));
}

#[test]
fn publish_remove_mine_deletes_personal_copy() {
    let fx = fixture();
    let (personal, host) = personal_host(&fx, "db", "db.internal");
    publish_with(
        &fx.paths,
        &*fx.store,
        &fx.team,
        &fx.share,
        &host,
        PublishOpts {
            remove_mine: true,
            ..PublishOpts::default()
        },
        &no_scan,
    )
    .unwrap();
    assert!(personal.get_host(host.id).unwrap().is_none());
    assert!(share_store(&fx, &fx.share)
        .list_hosts()
        .unwrap()
        .iter()
        .any(|h| h.name == "db"));
}

#[test]
fn publish_uid_is_creator_derived() {
    let fx = fixture();
    let (_p, host) = personal_host(&fx, "app", "app.internal");
    let out = publish_with(
        &fx.paths,
        &*fx.store,
        &fx.team,
        &fx.share,
        &host,
        PublishOpts::default(),
        &no_scan,
    )
    .unwrap();
    let st = share_store(&fx, &fx.share);
    let op = my_ops(&fx, &st)
        .into_iter()
        .find(|o| matches!(&o.body, OpBody::HostUpsert { host_uid, .. } if *host_uid == out.uid))
        .expect("the upsert op of the returned uid");
    let did = hex::decode(&fx.me).unwrap();
    // computed here from the formula of plan 3.2, not through the code under test
    let mut want = [0u8; 16];
    want[..8].copy_from_slice(&h8(&[b"sshub/team/uid/v1", &did]));
    want[8..].copy_from_slice(&h8(&[b"sshub/team/uid/v1", &did, &op.seq.to_be_bytes()]));
    assert_eq!(out.uid, want);
    assert_eq!(derive_host_uid(&fx.me, op.seq).unwrap(), want);
    // a different seq gives a different uid
    assert_ne!(derive_host_uid(&fx.me, op.seq + 1).unwrap(), want);
}

#[test]
fn publish_pins_host_key_in_same_batch() {
    let fx = fixture();
    let (_p, host) = personal_host(&fx, "pinned", "pinned.internal");
    let out = publish_with(
        &fx.paths,
        &*fx.store,
        &fx.team,
        &fx.share,
        &host,
        PublishOpts::default(),
        &|h: &SshHost| {
            assert_eq!(h.hostname.as_deref(), Some("pinned.internal"));
            assert_eq!(h.port, Some(2200));
            Ok([9u8; 32])
        },
    )
    .unwrap();
    assert_eq!(out.pin, Some([9u8; 32]));
    let st = share_store(&fx, &fx.share);
    let ops = my_ops(&fx, &st);
    let up = ops
        .iter()
        .position(
            |o| matches!(&o.body, OpBody::HostUpsert { host_uid, .. } if *host_uid == out.uid),
        )
        .unwrap();
    match &ops[up + 1].body {
        OpBody::Team(TeamOp::HostPin { host_uid, fp }) => {
            assert_eq!(*host_uid, out.uid);
            assert_eq!(*fp, [9u8; 32]);
        }
        other => panic!("expected the pin right after the upsert, got {other:?}"),
    }
    assert_eq!(ops[up + 1].seq, ops[up].seq + 1);
}

#[test]
fn publish_100_hosts_one_settle() {
    let fx = fixture();
    let src = share_store(&fx, &fx.share);
    let id = domain::identity(&fx.paths, &*fx.store, &fx.team).unwrap();
    let items: Vec<(HostFields, Option<[u8; 32]>)> = (0..100)
        .map(|i| {
            (
                HostFields {
                    name: Some(format!("h{i:03}")),
                    address: Some(format!("h{i:03}.internal")),
                    ..HostFields::default()
                },
                None,
            )
        })
        .collect();
    // the one batch call of the seed: 100 ops, one call, contiguous seqs
    let before = BATCH_CALLS.with(|c| c.get());
    let (uids, ops) = append_hosts(&src, &id, &items).unwrap();
    assert_eq!(BATCH_CALLS.with(|c| c.get()) - before, 1);
    assert_eq!((uids.len(), ops.len()), (100, 100));
    assert!(ops.windows(2).all(|w| w[1].seq == w[0].seq + 1));
    for (uid, op) in uids.iter().zip(&ops) {
        assert_eq!(*uid, derive_host_uid(&fx.me, op.seq).unwrap());
    }

    // copying them is again ONE batch call, not 100
    let before = BATCH_CALLS.with(|c| c.get());
    let copy = space_copy(&fx.paths, &*fx.store, &fx.team, &fx.share, "copy").unwrap();
    assert_eq!(BATCH_CALLS.with(|c| c.get()) - before, 1);
    let dst = share_store(&fx, &copy);
    assert_eq!(dst.list_hosts().unwrap().len(), 100);
    let upserts: Vec<u64> = my_ops(&fx, &dst)
        .iter()
        .filter(|o| matches!(o.body, OpBody::HostUpsert { .. }))
        .map(|o| o.seq)
        .collect();
    assert_eq!(upserts.len(), 100);
    assert!(upserts.windows(2).all(|w| w[1] == w[0] + 1));
}

#[test]
fn unpublish_deletes_host() {
    let fx = fixture();
    let (_p, host) = personal_host(&fx, "old", "old.internal");
    let out = publish_with(
        &fx.paths,
        &*fx.store,
        &fx.team,
        &fx.share,
        &host,
        PublishOpts::default(),
        &no_scan,
    )
    .unwrap();
    let st = share_store(&fx, &fx.share);
    assert!(st.list_hosts().unwrap().iter().any(|h| h.name == "old"));
    unpublish(&fx.paths, &*fx.store, &fx.team, &fx.share, &out.uid).unwrap();
    assert!(!st.list_hosts().unwrap().iter().any(|h| h.name == "old"));
    let last = my_ops(&fx, &st).pop().unwrap();
    assert!(matches!(last.body, OpBody::HostDelete { host_uid } if host_uid == out.uid));
}

fn fake_keyscan(dir: &std::path::Path, key: &[u8; 32], exit: i32) -> PathBuf {
    let mut blob = Vec::new();
    blob.extend_from_slice(&11u32.to_be_bytes());
    blob.extend_from_slice(b"ssh-ed25519");
    blob.extend_from_slice(&32u32.to_be_bytes());
    blob.extend_from_slice(key);
    let b64 = base64::engine::general_purpose::STANDARD.encode(blob);
    let path = dir.join("ssh-keyscan");
    // refuses to answer unless asked for exactly the ed25519 key
    let script = format!(
        "#!/bin/sh\n[ \"$1 $2\" = \"-t ed25519\" ] || exit 9\n\
         for a; do h=$a; done\n\
         echo \"# $h:22 SSH-2.0-fake\"\n\
         echo \"$h ssh-ed25519 {b64}\"\nexit {exit}\n"
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn capture_pin_matches_scanned_key() {
    let dir = tempfile::tempdir().unwrap();
    let key: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(7).wrapping_add(3));
    let prog = fake_keyscan(dir.path(), &key, 0);
    let mut host = SshHost::new("alias");
    host.hostname = Some("box.internal".into());
    host.port = Some(2222);
    assert_eq!(
        capture_pin_with(prog.to_str().unwrap(), &host).unwrap(),
        key
    );

    // a failing scanner is an error, not a zero key
    let bad = fake_keyscan(dir.path(), &key, 1);
    assert!(capture_pin_with(bad.to_str().unwrap(), &host).is_err());
    // a host name that looks like an option never reaches the scanner
    let mut evil = SshHost::new("-oProxyCommand=x");
    evil.hostname = None;
    assert!(capture_pin_with(prog.to_str().unwrap(), &evil).is_err());
    // the public entry point is the same code with the real program name
    let _ = capture_pin;
}

#[test]
fn space_copy_is_hosts_only() {
    let fx = fixture();
    let src = share_store(&fx, &fx.share);
    let id = domain::identity(&fx.paths, &*fx.store, &fx.team).unwrap();
    append_hosts(
        &src,
        &id,
        &[
            (
                HostFields {
                    name: Some("a".into()),
                    address: Some("a.internal".into()),
                    ..Default::default()
                },
                None,
            ),
            (
                HostFields {
                    name: Some("b".into()),
                    address: Some("b.internal".into()),
                    ..Default::default()
                },
                None,
            ),
        ],
    )
    .unwrap();
    src.sync_append_local(
        &id,
        OpBody::GroupUpsert {
            group_uid: [5u8; 16],
            fields: crate::sync::oplog::GroupFields {
                name: Some("prod".into()),
                ..Default::default()
            },
        },
    )
    .unwrap();

    let copy = space_copy(&fx.paths, &*fx.store, &fx.team, &fx.share, "second").unwrap();
    assert_ne!(copy, fx.share);
    let dst = share_store(&fx, &copy);
    let mut names: Vec<String> = dst
        .list_hosts()
        .unwrap()
        .into_iter()
        .map(|h| h.name)
        .collect();
    names.sort();
    assert_eq!(names, ["a", "b"]);
    // nothing but host upserts in the copy's own log besides the genesis of the space
    for op in my_ops(&fx, &dst) {
        assert!(
            matches!(
                op.body,
                OpBody::HostUpsert { .. } | OpBody::Team(TeamOp::ShareCreate { .. })
            ),
            "unexpected op in the copy: {:?}",
            op.body
        );
    }
    // no group, no identity came along
    assert!(dst.list_groups().unwrap().iter().all(|g| g.name != "prod"));
}

#[test]
fn add_device_invite_binds_to_me() {
    let fx = fixture();
    let (link, _) = add_device_invite_local(&fx.paths, &*fx.store, &fx.team).unwrap();
    assert_eq!(link.team, fx.team);
    assert!(matches!(&link.approver, Approver::Device(d) if *d == fx.me));
    let roster_store = domain::open(&fx.paths, &fx.team, &fx.team, DomainKind::Roster).unwrap();
    let row = roster::invite(&roster_store, &link.invite)
        .unwrap()
        .expect("invite op in the roster");
    assert_eq!(row.for_member, Some(fx.member));
    assert!(matches!(&row.approver, Approver::Device(d) if *d == fx.me));
    // the link round-trips through its string form
    assert_eq!(
        invite::link_parse(&invite::link_encode(&link))
            .unwrap()
            .invite,
        link.invite
    );
}

fn claim_for(hub_pub: &DevicePublic) -> ClaimString {
    ClaimString {
        hub: "new-hub.example:2222".into(),
        hub_fp: [2u8; 32],
        hub_device: hub_pub.device_id(),
        hub_pub: hub_pub.clone(),
        ssh_seed: [3u8; 32],
        code: [4u8; 32],
        genesis: None,
    }
}

#[test]
fn rekey_all_builds_hubkey_per_domain() {
    let fx = fixture();
    // a Hub this log never saw: every domain still gets a HubKey wrapped to claim.hub_pub
    let new_hub = DeviceIdentity::generate().public();
    let claim = claim_for(&new_hub);
    let domains = domain::list(&fx.paths, &fx.team).unwrap();
    let before: Vec<_> = domains
        .iter()
        .map(|(d, k)| roster::hub(&domain::open(&fx.paths, &fx.team, d, *k).unwrap()).ok())
        .collect();
    let report = rekey_local(
        &fx.paths,
        &fx.team,
        &domain::identity(&fx.paths, &*fx.store, &fx.team).unwrap(),
        &claim,
    )
    .unwrap();
    assert!(report.iter().all(|(_, ok)| *ok));
    for ((d, k), cur) in domains.iter().zip(&before) {
        let st = domain::open(&fx.paths, &fx.team, d, *k).unwrap();
        let last = my_ops(&fx, &st).pop().unwrap();
        match last.body {
            OpBody::Team(TeamOp::HubKey { hub, relay, .. }) => {
                assert_eq!(hub.generation, cur.as_ref().map_or(1, |c| c.generation + 1));
                assert_eq!(hub.prev, cur.as_ref().map(|c| c.op));
                assert_eq!(relay, new_hub);
            }
            other => panic!("expected HubKey, got {other:?}"),
        }
    }
}

#[test]
fn rekey_all_reports_per_domain() {
    let fx = fixture();
    let domains = domain::list(&fx.paths, &fx.team).unwrap();
    assert!(domains.len() >= 2, "roster and the first space");

    // the claim's relay key: one HubKey per domain, generation 2, pointing at the claim
    let claim = claim_for(&fx.relay);
    let ops_before: Vec<usize> = domains
        .iter()
        .map(|(d, k)| my_ops(&fx, &domain::open(&fx.paths, &fx.team, d, *k).unwrap()).len())
        .collect();
    let report = rekey_local(
        &fx.paths,
        &fx.team,
        &domain::identity(&fx.paths, &*fx.store, &fx.team).unwrap(),
        &claim,
    )
    .unwrap();
    assert_eq!(report.len(), domains.len());
    assert!(report.iter().all(|(_, ok)| *ok));
    let mut ids: Vec<_> = report.iter().map(|(d, _)| *d).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), domains.len(), "one entry per domain");
    for ((d, k), before) in domains.iter().zip(&ops_before) {
        let st = domain::open(&fx.paths, &fx.team, d, *k).unwrap();
        let tip = roster::hub(&st).unwrap();
        assert_eq!(
            (tip.address.as_str(), tip.ssh_fp),
            ("new-hub.example:2222", [2u8; 32])
        );
        if matches!(k, DomainKind::Roster) {
            assert_eq!(tip.generation, 2);
        }
        assert_eq!(my_ops(&fx, &st).len(), before + 1);
    }

    // resumable: a second run appends nothing and still reports every domain done
    let again = rekey_local(
        &fx.paths,
        &fx.team,
        &domain::identity(&fx.paths, &*fx.store, &fx.team).unwrap(),
        &claim,
    )
    .unwrap();
    assert!(again.iter().all(|(_, ok)| *ok));
    for ((d, k), before) in domains.iter().zip(&ops_before) {
        let st = domain::open(&fx.paths, &fx.team, d, *k).unwrap();
        assert_eq!(my_ops(&fx, &st).len(), before + 1);
    }
}

fn pub_once(
    fx: &Fx,
    host: &ManagedHost,
    opts: PublishOpts,
) -> anyhow::Result<crate::team::publish::PublishedHost> {
    publish_with(
        &fx.paths, &*fx.store, &fx.team, &fx.share, host, opts, &no_scan,
    )
}

#[test]
fn publish_is_upsert_same_uid_changed_fields_only() {
    let fx = fixture();
    let (personal, host) = personal_host(&fx, "web", "web.internal");
    let first = pub_once(&fx, &host, PublishOpts::default()).unwrap();
    assert!(!first.unchanged);
    // the mapping file records it
    let map: serde_json::Value = serde_json::from_slice(
        &std::fs::read(domain::team_dir(&fx.paths, &fx.team).join("published.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        map[fx.share.hex()]["web"],
        crate::store::uid_hex(&first.uid)
    );

    let mut changed = host.clone();
    changed.address = "web2.internal".into();
    let _ = &personal;
    let second = pub_once(&fx, &changed, PublishOpts::default()).unwrap();
    assert_eq!(second.uid, first.uid);
    assert!(!second.unchanged);
    let st = share_store(&fx, &fx.share);
    let last = my_ops(&fx, &st).pop().unwrap();
    match last.body {
        OpBody::HostUpsert { host_uid, fields } => {
            assert_eq!(host_uid, first.uid);
            assert_eq!(fields.address, Some("web2.internal".to_string()));
            // nothing else rides along
            assert_eq!(fields.name, None);
            assert_eq!(fields.port, None);
            assert_eq!(fields.username, None);
        }
        other => panic!("expected an upsert, got {other:?}"),
    }
    let hosts = st.list_hosts().unwrap();
    assert_eq!(hosts.iter().filter(|h| h.name == "web").count(), 1);
    assert_eq!(
        hosts.iter().find(|h| h.name == "web").unwrap().address,
        "web2.internal"
    );
}

#[test]
fn publish_unchanged_appends_nothing() {
    let fx = fixture();
    let (_p, host) = personal_host(&fx, "web", "web.internal");
    let first = pub_once(&fx, &host, PublishOpts::default()).unwrap();
    let st = share_store(&fx, &fx.share);
    let before = my_ops(&fx, &st).len();
    let again = pub_once(&fx, &host, PublishOpts::default()).unwrap();
    assert!(again.unchanged);
    assert_eq!(again.uid, first.uid);
    assert_eq!(my_ops(&fx, &st).len(), before);
}

#[test]
fn publish_new_flag_forces_new_uid() {
    let fx = fixture();
    let (_p, host) = personal_host(&fx, "web", "web.internal");
    let first = pub_once(&fx, &host, PublishOpts::default()).unwrap();
    let second = pub_once(
        &fx,
        &host,
        PublishOpts {
            new: true,
            ..PublishOpts::default()
        },
    )
    .unwrap();
    assert_ne!(second.uid, first.uid);
    assert!(!second.unchanged);
    let map: serde_json::Value = serde_json::from_slice(
        &std::fs::read(domain::team_dir(&fx.paths, &fx.team).join("published.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        map[fx.share.hex()]["web"],
        crate::store::uid_hex(&second.uid)
    );
}

#[test]
fn publish_refuses_name_held_by_other_member() {
    let fx = fixture();
    let src = share_store(&fx, &fx.share);
    let id = domain::identity(&fx.paths, &*fx.store, &fx.team).unwrap();
    // a host of that name that this device never published through `publish` (no mapping entry)
    append_hosts(
        &src,
        &id,
        &[(
            HostFields {
                name: Some("web".into()),
                address: Some("theirs.internal".into()),
                ..Default::default()
            },
            None,
        )],
    )
    .unwrap();
    let (_p, host) = personal_host(&fx, "web", "web.internal");
    let before = my_ops(&fx, &src).len();
    let err = pub_once(&fx, &host, PublishOpts::default())
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "Can't publish web: the space main already has a host with that name, added by owner. \
         Rename yours or ask owner to change it."
    );
    assert_eq!(my_ops(&fx, &src).len(), before, "nothing was appended");
}

#[test]
fn unpublish_by_name_maps_and_deletes() {
    let fx = fixture();
    let (_p, host) = personal_host(&fx, "web", "web.internal");
    let out = pub_once(&fx, &host, PublishOpts::default()).unwrap();
    let got = unpublish_by_name(&fx.paths, &*fx.store, &fx.team, &fx.share, "main/web").unwrap();
    assert_eq!(got, Some(out.uid));
    let st = share_store(&fx, &fx.share);
    assert!(!st.list_hosts().unwrap().iter().any(|h| h.name == "web"));
    assert!(
        matches!(my_ops(&fx, &st).pop().unwrap().body, OpBody::HostDelete { host_uid } if host_uid == out.uid)
    );
    let map: serde_json::Value = serde_json::from_slice(
        &std::fs::read(domain::team_dir(&fx.paths, &fx.team).join("published.json")).unwrap(),
    )
    .unwrap();
    assert!(map.get(fx.share.hex()).is_none());
}

#[test]
fn unpublish_unmapped_is_none() {
    let fx = fixture();
    let st = share_store(&fx, &fx.share);
    let before = my_ops(&fx, &st).len();
    assert_eq!(
        unpublish_by_name(&fx.paths, &*fx.store, &fx.team, &fx.share, "ghost").unwrap(),
        None
    );
    assert_eq!(my_ops(&fx, &st).len(), before);
}

#[test]
fn a_republish_captures_a_changed_host_key_and_only_then() {
    let fx = fixture();
    let (_p, host) = personal_host(&fx, "pinned", "pinned.internal");
    let with_key = |key: [u8; 32]| {
        publish_with(
            &fx.paths,
            &*fx.store,
            &fx.team,
            &fx.share,
            &host,
            PublishOpts::default(),
            &move |_: &SshHost| Ok(key),
        )
        .unwrap()
    };
    let pins = |st: &LauncherStore| {
        my_ops(&fx, st)
            .into_iter()
            .filter_map(|o| match o.body {
                OpBody::Team(TeamOp::HostPin { host_uid, fp }) => Some((host_uid, fp)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let first = with_key([1u8; 32]);
    assert_eq!(first.pin, Some([1u8; 32]));
    let st = share_store(&fx, &fx.share);
    assert_eq!(pins(&st), vec![(first.uid, [1u8; 32])]);

    // the same key again: nothing to update, nothing appended, the pin is still reported
    let same = with_key([1u8; 32]);
    assert!(same.unchanged);
    assert_eq!(same.pin, Some([1u8; 32]));
    assert_eq!(pins(&st).len(), 1);

    // the host's key changed: a HostPin of the same uid is appended and returned
    let changed = with_key([2u8; 32]);
    assert_eq!(changed.uid, first.uid);
    assert!(!changed.unchanged);
    assert_eq!(changed.pin, Some([2u8; 32]));
    assert_eq!(
        pins(&st),
        vec![(first.uid, [1u8; 32]), (first.uid, [2u8; 32])]
    );

    // a scan that fails changes nothing
    let failed = pub_once(&fx, &host, PublishOpts::default()).unwrap();
    assert!(failed.unchanged && failed.pin.is_none());
    assert_eq!(pins(&st).len(), 2);
}
