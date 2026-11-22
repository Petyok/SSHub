//! Review rules (plan 2.3 A5, design 5.2): the tuple of fields that can run code, forward keys or re-point a hop
//! is tier B; everything else applies at once. Tier B is held per device and approved in groups by value.

use rand_chacha::ChaCha8Rng;
use rand_core::{RngCore, SeedableRng};
use sshub_sync_proto::oplog::tier::{FieldClass, GROUP_FIELDS, HOST_FIELDS};
use sshub_sync_proto::oplog::{GroupFields, HostFields, Op, OpBody, OpTier};
use sshub_sync_proto::team::*;
use sshub_sync_proto::uid::{uid_hex, Uid};

use super::authority::harness::{Actor, W};
use super::authority::matrix::run_named;
use super::authority::property::{group, host, host_edit, share_world};
use crate::team::review::{self, tier_of, CAP_LINE_AFTER};

const TIER: (&str, &str) = ("pending", "tier");

fn pending_tier(w: &W, op: &Op) -> bool {
    let (s, r) = w.state(op);
    (s.as_str(), r.as_deref()) == (TIER.0, Some(TIER.1))
}

/// `tier_of` on the world's own store (it reads the approved ops).
fn tier(w: &W, op: &Op) -> OpTier {
    w.store.with_conn(|c| tier_of(c, op)).expect("tier_of")
}

/// A share with the owner and one writer `w1`.
fn world() -> (W, Actor, Actor) {
    let (mut w, owner) = share_world();
    let w1 = w.actor("w1");
    w.add_member(&owner, &w1, Role::Writer);
    (w, owner, w1)
}

/// The host field `name` set to a value that is non-empty and not the default; panics on a name this test does
/// not know, so a field added to the table forces a decision here.
fn host_field(name: &str) -> HostFields {
    let mut f = HostFields::default();
    match name {
        "name" => f.name = Some("n".into()),
        "label" => f.label = Some(Some("l".into())),
        "address" => f.address = Some("a.example".into()),
        "port" => f.port = Some(Some(2222)),
        "username" => f.username = Some(Some("u".into())),
        "proxy_jump" => f.proxy_jump = Some(Some("jump.example".into())),
        "forward_agent" => f.forward_agent = Some(Some(true)),
        "remote_command" => f.remote_command = Some(Some("id".into())),
        "transport" => f.transport = Some(Some("mosh".into())),
        "environment" => f.environment = Some(Some("A=1".into())),
        "os_icon" => f.os_icon = Some(Some("linux".into())),
        "tags" => f.tags = Some(vec!["t".into()]),
        "notes" => f.notes = Some(Some("n".into())),
        "favorite" => f.favorite = Some(true),
        "secret_lookup" => f.secret_lookup = Some(Some("k".into())),
        "has_password" => f.has_password = Some(true),
        "group_uids" => f.group_uids = Some(vec![[1u8; 16]]),
        "identity_uid" => f.identity_uid = Some(Some([1u8; 16])),
        other => panic!("host field {other} is not mapped in this test"),
    }
    f
}

fn group_field(name: &str) -> GroupFields {
    let mut f = GroupFields::default();
    match name {
        "name" => f.name = Some("g".into()),
        "default_identity_uid" => f.default_identity_uid = Some(Some([1u8; 16])),
        "default_username" => f.default_username = Some(Some("u".into())),
        "default_port" => f.default_port = Some(Some(2222)),
        "default_proxy_jump" => f.default_proxy_jump = Some(Some("jump.example".into())),
        "default_transport" => f.default_transport = Some(Some("mosh".into())),
        "default_forward_agent" => f.default_forward_agent = Some(Some(true)),
        "parent_uid" => f.parent_uid = Some(Some([1u8; 16])),
        other => panic!("group field {other} is not mapped in this test"),
    }
    f
}

/// Every replicated field of the two tables, one op each: tier B exactly for the tuple (`forward_agent`,
/// `remote_command`, `environment`, `transport`, `proxy_jump`; the three group defaults of the same), tier A for
/// the rest (`address`, `port`, `username` and the like apply at once, design 5.2 and scenario 100).
#[test]
fn tier_function_table() {
    const HOST_TUPLE: [&str; 5] = [
        "forward_agent",
        "remote_command",
        "environment",
        "transport",
        "proxy_jump",
    ];
    const GROUP_TUPLE: [&str; 3] = [
        "default_forward_agent",
        "default_transport",
        "default_proxy_jump",
    ];
    let (mut w, _owner, w1) = world();
    let uid = [7u8; 16];
    for (name, class) in HOST_FIELDS {
        if *class == FieldClass::LocalOnly {
            continue;
        }
        let op = w.op_body(
            &w1,
            OpBody::HostUpsert {
                host_uid: uid,
                fields: host_field(name),
            },
        );
        let want = if HOST_TUPLE.contains(name) {
            OpTier::Yellow
        } else {
            OpTier::Green
        };
        assert_eq!(tier(&w, &op), want, "host field {name}");
    }
    for (name, class) in GROUP_FIELDS {
        if *class == FieldClass::LocalOnly {
            continue;
        }
        let op = w.op_body(
            &w1,
            OpBody::GroupUpsert {
                group_uid: uid,
                fields: group_field(name),
            },
        );
        let want = if GROUP_TUPLE.contains(name) {
            OpTier::Yellow
        } else {
            OpTier::Green
        };
        assert_eq!(tier(&w, &op), want, "group field {name}");
    }
}

/// Clearing a field or setting the empty tuple (`false`, `ssh`, blank) never prompts, and the op applies.
#[test]
fn empty_tuple_never_prompts() {
    let (mut w, _owner, w1) = world();
    let (h, uid) = host(&mut w, &w1, "plain", |f| {
        f.forward_agent = Some(Some(false));
        f.remote_command = Some(None);
        f.proxy_jump = Some(Some(String::new()));
        f.transport = Some(Some("ssh".into()));
        f.environment = Some(Some("  ".into()));
    });
    assert_eq!(w.state(&h), ("applied".to_string(), None));
    let clear = host_edit(
        &mut w,
        &w1,
        uid,
        HostFields {
            forward_agent: Some(None),
            proxy_jump: Some(None),
            ..Default::default()
        },
    );
    assert_eq!(w.state(&clear), ("applied".to_string(), None));
    assert!(review::groups(&w.store).unwrap().is_empty());
}

/// A foreign host planted as the hop of another host (`#<uid hex>` in `proxy_jump`) is held, not applied.
#[test]
fn planted_host_as_hop_is_tier_b() {
    let (mut w, _owner, w1) = world();
    let (planted, pu) = host(&mut w, &w1, "planted", |_| {});
    assert!(w.applied(&planted));
    let (via, _) = host(&mut w, &w1, "via", |f| {
        f.proxy_jump = Some(Some(format!("#{}", uid_hex(&pu))));
    });
    assert!(pending_tier(&w, &via));
    let gs = review::groups(&w.store).unwrap();
    assert_eq!(gs.len(), 1);
    assert!(gs[0].summary.contains("proxy_jump"), "{}", gs[0].summary);
}

/// A group default is held as ONE op (the default itself); hosts created in the group afterwards apply at once
/// (they carry no tuple field of their own) and the approval of the default is one review line.
/// The per-host effective tuple of design 5.2 is not computed in the authority function (see property test
/// `later_group_default_holds_earlier_hosts`).
#[test]
fn group_default_fills_new_hosts_holds_each() {
    let (mut w, _owner, w1) = world();
    let (_g, gu) = group(&mut w, &w1, "prod", |f| {
        f.default_proxy_jump = Some(Some("jump.example".into()));
    });
    let hosts: Vec<Op> = ["a", "b", "c"]
        .iter()
        .map(|n| host(&mut w, &w1, n, |f| f.group_uids = Some(vec![gu])).0)
        .collect();
    for h in &hosts {
        assert!(w.applied(h));
    }
    let gs = review::groups(&w.store).unwrap();
    assert_eq!(gs.len(), 1, "the default is one line, grouped by value");
    assert_eq!(gs[0].ops.len(), 1);
}

/// Three hosts with one hop value from one author are one line; approving it applies all of them, and the same
/// hop from another author applies at once too (a known hop is known by value, design 5.2).
#[test]
fn approve_hop_applies_all_users() {
    let (mut w, owner, w1) = world();
    let w2 = w.actor("w2");
    w.add_member(&owner, &w2, Role::Writer);
    let hop = |f: &mut HostFields| f.proxy_jump = Some(Some("jump.example".into()));
    let mine: Vec<Op> = ["a", "b", "c"]
        .iter()
        .map(|n| host(&mut w, &w1, n, hop).0)
        .collect();
    let (theirs, _) = host(&mut w, &w2, "d", hop);
    for h in &mine {
        assert!(pending_tier(&w, h));
    }
    let gs = review::groups(&w.store).unwrap();
    assert_eq!(gs.len(), 2, "one line per author and value");
    let line = gs.iter().find(|g| g.author == w1.device()).unwrap();
    assert_eq!(line.ops.len(), 3);
    assert_eq!(review::approve_group(&w.store, &line.id).unwrap(), 3);
    for h in &mine {
        assert!(w.applied(h));
    }
    assert!(
        w.applied(&theirs),
        "the same approved hop of another author applies"
    );
}

/// Approving a held `remote_command` re-projects the host: on a receiver fed through the real ingest path the
/// hosts row has no command while the op is held, and has it after the approval (the entity changed state
/// outside the settle's transitions).
#[test]
fn approve_held_field_reaches_the_hosts_table() {
    let (mut w, _owner, w1) = world();
    let (op, _) = host(&mut w, &w1, "run", |f| {
        f.remote_command = Some(Some("uptime".into()))
    });
    assert!(pending_tier(&w, &op));
    let r = w.replay(&[], 1);
    let mut ops = w.all_ops();
    ops.sort_by_key(|o| (o.lamport, o.device_id.clone(), o.seq));
    for o in ops {
        r.store.sync_ingest(o).expect("ingest");
    }
    let held = r.store.get_host_by_name("run").unwrap();
    assert!(
        held.is_none_or(|h| h.remote_command.is_none()),
        "a held field is not in the host row"
    );
    let gs = review::groups(&r.store).unwrap();
    assert_eq!(review::approve_group(&r.store, &gs[0].id).unwrap(), 1);
    let host = r.store.get_host_by_name("run").unwrap().expect("host row");
    assert_eq!(host.remote_command.as_deref(), Some("uptime"));
}

/// An approved hop applies a later host that uses it at once; a different hop, and any other approved tuple
/// value (`remote_command`), still hold a newcomer (design 5.2: approved hops are remembered, the rest is per
/// host).
#[test]
fn approved_hop_is_known_but_other_values_are_per_host() {
    let (mut w, _owner, w1) = world();
    let hop = |f: &mut HostFields| f.proxy_jump = Some(Some("jumpA".into()));
    let rc = |f: &mut HostFields| f.remote_command = Some(Some("tmux attach".into()));
    let (first_hop, _) = host(&mut w, &w1, "h1", hop);
    let (first_rc, _) = host(&mut w, &w1, "r1", rc);
    assert!(pending_tier(&w, &first_hop) && pending_tier(&w, &first_rc));
    for g in review::groups(&w.store).unwrap() {
        review::approve_group(&w.store, &g.id).unwrap();
    }
    assert!(w.applied(&first_hop) && w.applied(&first_rc));
    let (later_hop, _) = host(&mut w, &w1, "h2", hop);
    assert_eq!(
        w.state(&later_hop),
        ("applied".to_string(), None),
        "a known hop"
    );
    let (other_hop, _) = host(&mut w, &w1, "h3", |f| {
        f.proxy_jump = Some(Some("jumpB".into()))
    });
    assert!(pending_tier(&w, &other_hop), "another hop is not known");
    let (later_rc, _) = host(&mut w, &w1, "r2", rc);
    assert!(
        pending_tier(&w, &later_rc),
        "an approved remote_command is per host"
    );
    // a hop together with another tuple field is held
    let (mixed, _) = host(&mut w, &w1, "m1", |f| {
        f.proxy_jump = Some(Some("jumpA".into()));
        f.forward_agent = Some(Some(true));
    });
    assert!(pending_tier(&w, &mixed));
}

/// More than `CAP_LINE_AFTER` held items from one author are ONE paged line: reject works, approve is refused.
#[test]
fn cap_line_cannot_approve_as_one() {
    let (mut w, _owner, w1) = world();
    let ops: Vec<Op> = (0..=CAP_LINE_AFTER)
        .map(|i| {
            host(&mut w, &w1, &format!("h{i}"), |f| {
                f.forward_agent = Some(Some(true))
            })
            .0
        })
        .collect();
    for o in &ops {
        assert!(pending_tier(&w, o), "never rejected at ingest, held");
    }
    let gs = review::groups(&w.store).unwrap();
    assert_eq!(gs.len(), 1);
    assert!(gs[0].paged);
    assert!(review::approve_group(&w.store, &gs[0].id).is_err());
    for o in &ops {
        assert!(pending_tier(&w, o), "a refused approval changes nothing");
    }
    assert_eq!(
        review::reject_group(&w.store, &gs[0].id).unwrap(),
        ops.len()
    );
    for o in &ops {
        assert_eq!(w.state(o).0, "rejected");
    }
}

/// A pin by the host creator that nobody contradicts applies; a pin by anyone else, and both sides of a
/// changed pin, are tier B.
#[test]
fn pin_change_or_first_pin_on_existing_host_is_tier_b() {
    let (mut w, owner, w1) = world();
    let w2 = w.actor("w2");
    w.add_member(&owner, &w2, Role::Writer);
    let (_h, u1) = host(&mut w, &w1, "pinned", |_| {});
    let pin = |w: &mut W, who: &Actor, fp: u8| {
        let op = w.op(
            who,
            TeamOp::HostPin {
                host_uid: u1,
                fp: [fp; 32],
            },
        );
        w.feed_one(&op);
        op
    };
    let own = pin(&mut w, &w1, 1);
    assert!(w.applied(&own), "the creator's own first pin");
    let same = pin(&mut w, &w1, 1);
    assert!(w.applied(&same), "the same key again");
    let foreign = pin(&mut w, &w2, 1);
    assert!(pending_tier(&w, &foreign), "a pin by another device");
    let change = pin(&mut w, &w1, 2);
    assert!(pending_tier(&w, &change), "a changed pin");
    assert!(
        pending_tier(&w, &own),
        "the earlier pin is contradicted too: a function of the set"
    );
}

#[test]
fn uid_creator_derivation() {
    run_named("content_uid_derived_from_no_op_is_void");
    run_named("writer_content_in_share_is_applied_and_foreign_edit_is_an_edit");
}

/// Seeded random host and group ops from one writer: an op applies without a human exactly when it sets no tuple
/// field to a non-default value, so no sequence of ops changes the tuple without a tier B hold.
#[test]
fn property_no_op_sequence_changes_tuple_without_tier_b() {
    fn text(r: &mut ChaCha8Rng, vals: &[&str]) -> Option<Option<String>> {
        match r.next_u32() % 4 {
            0 => None,
            1 => Some(None),
            _ => Some(Some(vals[(r.next_u32() as usize) % vals.len()].to_string())),
        }
    }
    fn blank(v: &Option<Option<String>>, skip: &str) -> bool {
        !matches!(v, Some(Some(s)) if !s.trim().is_empty() && s != skip)
    }
    let mut rng = ChaCha8Rng::seed_from_u64(0xA5_0001);
    for _world in 0..20 {
        let (mut w, _owner, w1) = world();
        let mut hosts: Vec<Uid> = Vec::new();
        let mut groups: Vec<Uid> = Vec::new();
        for _ in 0..15 {
            let is_group = rng.next_u32() % 4 == 0;
            let (op, safe) = if is_group {
                let f = GroupFields {
                    name: Some(format!("g{}", rng.next_u32() % 5)),
                    default_proxy_jump: text(&mut rng, &["", "jump.example"]),
                    default_transport: text(&mut rng, &["ssh", "mosh"]),
                    default_forward_agent: match rng.next_u32() % 3 {
                        0 => None,
                        1 => Some(Some(false)),
                        _ => Some(Some(true)),
                    },
                    default_port: Some(Some(2222)),
                    ..Default::default()
                };
                let safe = blank(&f.default_proxy_jump, "")
                    && blank(&f.default_transport, "ssh")
                    && f.default_forward_agent != Some(Some(true));
                let uid = if !groups.is_empty() && rng.next_u32() % 2 == 0 {
                    groups[(rng.next_u32() as usize) % groups.len()]
                } else {
                    let u = w.new_uid(&w1);
                    groups.push(u);
                    u
                };
                (
                    w.op_body(
                        &w1,
                        OpBody::GroupUpsert {
                            group_uid: uid,
                            fields: f,
                        },
                    ),
                    safe,
                )
            } else {
                let f = HostFields {
                    name: Some(format!("h{}", rng.next_u32() % 50)),
                    address: Some("x.example".into()),
                    proxy_jump: text(&mut rng, &["", "jump.example"]),
                    remote_command: text(&mut rng, &["", "id"]),
                    environment: text(&mut rng, &["", "A=1"]),
                    transport: text(&mut rng, &["ssh", "mosh"]),
                    forward_agent: match rng.next_u32() % 3 {
                        0 => None,
                        1 => Some(Some(false)),
                        _ => Some(Some(true)),
                    },
                    notes: text(&mut rng, &["n"]),
                    ..Default::default()
                };
                let safe = blank(&f.proxy_jump, "")
                    && blank(&f.remote_command, "")
                    && blank(&f.environment, "")
                    && blank(&f.transport, "ssh")
                    && f.forward_agent != Some(Some(true));
                let uid = if !hosts.is_empty() && rng.next_u32() % 2 == 0 {
                    hosts[(rng.next_u32() as usize) % hosts.len()]
                } else {
                    let u = w.new_uid(&w1);
                    hosts.push(u);
                    u
                };
                (
                    w.op_body(
                        &w1,
                        OpBody::HostUpsert {
                            host_uid: uid,
                            fields: f,
                        },
                    ),
                    safe,
                )
            };
            w.feed_one(&op);
            if safe {
                assert_eq!(w.state(&op), ("applied".to_string(), None), "{:?}", op.body);
            } else {
                assert!(pending_tier(&w, &op), "{:?} -> {:?}", op.body, w.state(&op));
            }
        }
    }
}
