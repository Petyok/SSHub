//! Codec, domain-in-signed-bytes, ids and static-rule tests of the team op set.
//! Regenerate the generated vectors: `SSHUB_EMIT_VECTORS=1 cargo test -p sshub-sync-proto team::`.

use super::ops::*;
use super::{canonical, ids, static_rules};
use crate::crypto::{device_id_of, DeviceIdentity, DevicePublic, ALG_CURRENT};
use crate::oplog::{canonical::encode_op, tier::body_tier, Op, OpBody, OpTier};
use serde_json::{json, Value};

fn vec_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/vectors/team")
}

fn read_vec(name: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(vec_dir().join(name)).unwrap()).unwrap()
}

fn emit(name: &str, v: &Value) {
    if std::env::var("SSHUB_EMIT_VECTORS").is_ok() {
        std::fs::create_dir_all(vec_dir()).unwrap();
        std::fs::write(
            vec_dir().join(name),
            serde_json::to_string_pretty(v).unwrap() + "\n",
        )
        .unwrap();
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn dp(n: u8) -> DevicePublic {
    DevicePublic {
        ed25519_pub: [n; 32],
        x25519_pub: [n.wrapping_add(1); 32],
        mlkem_pub: vec![n, n, n],
    }
}

fn dev_id(n: u8) -> String {
    format!("{n:02x}").repeat(8)
}

fn gr(n: u8) -> GrantRef {
    GrantRef {
        op: [n; 32],
        device: dev_id(n),
    }
}

fn did(n: u8) -> DomainId {
    DomainId([n; 8])
}

fn cut(n: u8) -> Cut {
    Cut {
        device: dev_id(n),
        last_seq: 7,
        last_hash: [n; 32],
        target_basis: Some(gr(n)),
        target_role_basis: gr(n + 1),
        last_seen_counter: 3,
        void_recovery: true,
    }
}

fn hub(prev: bool) -> HubRef {
    HubRef {
        address: "hub.example:2222".into(),
        ssh_fp: [9; 32],
        generation: 4,
        prev: prev.then_some([8; 32]),
    }
}

fn rotate() -> ShareKeyRotateBody {
    ShareKeyRotateBody {
        share: did(5),
        key_epoch: 2,
        key_id: [6; 32],
        prev_key_id: Some([7; 32]),
        basis: gr(1),
        seen: vec![SeenHead {
            device: dev_id(2),
            seq: 9,
            op: [3; 32],
        }],
        cause: RotateCause::Removal,
        cuts: vec![cut(4)],
        recipients: vec![dev_id(5), dev_id(6)],
        grants: vec![Grant {
            device: dev_id(5),
            wrapped: vec![1, 2, 3, 4],
        }],
        history_links: vec![HistoryLink {
            epoch: 1,
            wrapped: vec![5, 6],
        }],
    }
}

/// One op of every variant, with every `Option` both set and unset across the set.
fn all_variants() -> Vec<TeamOp> {
    let dev = |n| Dev {
        member: did(n),
        device: dp(n),
        name: format!("laptop \"{n}\" \u{e9}"),
    };
    vec![
        TeamOp::TeamCreate {
            team: did(1),
            nonce: [2; 16],
            name: "Acme".into(),
            preset: Preset::Company,
            k: 2,
            min_format: 1,
            owner: dev(3),
            relay: dp(4),
            hub: hub(false),
        },
        TeamOp::MemberAdd {
            member: did(1),
            device: dp(2),
            name: "bob".into(),
            role: Role::Writer,
            invite: Some(did(3)),
            spaces: vec![did(4), did(5)],
            basis: gr(6),
        },
        TeamOp::MemberRemove {
            member: did(1),
            cuts: vec![cut(2), cut(3)],
            basis: gr(4),
        },
        TeamOp::MemberRoleSet {
            member: did(1),
            role: Role::Reader,
            devices: vec![RoleBoundary {
                device: dev_id(2),
                effective_after_seq: 11,
            }],
            target_basis: None,
            target_role_basis: gr(3),
            basis: gr(4),
        },
        TeamOp::MemberDeviceAdd {
            member: did(1),
            device: dp(2),
            name: "phone".into(),
            via_recovery: true,
            basis: gr(3),
        },
        TeamOp::MemberRecoveryRegister {
            member: did(1),
            recovery: dp(2),
            argon2: Argon2Profile {
                m_kib: 1_048_576,
                t: 3,
                p: 1,
            },
            basis: gr(3),
        },
        TeamOp::MemberRecoveryReplace {
            member: did(1),
            recovery: Some(dp(2)),
            argon2: Some(Argon2Profile {
                m_kib: 1024,
                t: 1,
                p: 1,
            }),
            basis: gr(3),
        },
        TeamOp::RecoveryReject { cut_hash: [1; 32] },
        TeamOp::HostPin {
            host_uid: [2; 16],
            fp: [3; 32],
        },
        TeamOp::ExposureAck {
            removal: [1; 32],
            cred_ids: vec![[2; 32], [3; 32]],
            reason: "rotated by hand".into(),
            basis: gr(4),
        },
        TeamOp::OwnerTransfer {
            new_owner: did(1),
            basis: gr(2),
        },
        TeamOp::OwnerTransferPropose {
            new_owner: did(1),
            owner_seen: vec![SeqSeen {
                device: dev_id(2),
                seq: 5,
            }],
            basis: gr(3),
        },
        TeamOp::OwnerTransferConfirm {
            propose: [1; 32],
            basis: gr(2),
        },
        TeamOp::OwnerTransferCancel { propose: [1; 32] },
        TeamOp::InviteCreate {
            invite: did(1),
            approver: Approver::Device(dev_id(2)),
            role: Role::Admin,
            spaces: vec![did(3)],
            for_member: Some(did(4)),
            expiry: 1_893_452_400,
            ssh_pub: [5; 32],
            label: "alice".into(),
            basis: gr(6),
        },
        TeamOp::InviteRevoke { invite: did(1) },
        TeamOp::HubKey {
            hub: hub(true),
            relay: dp(2),
            basis: gr(3),
        },
        TeamOp::ShareCreate {
            share: did(1),
            nonce: [2; 16],
            name: "main".into(),
            creds: CredsMode::None,
            relay: dp(3),
            creator: dev(4),
            basis: gr(5),
        },
        TeamOp::ShareCredsEnable {
            share: did(1),
            rotate: rotate(),
            basis: gr(2),
        },
        TeamOp::ShareMemberAdd {
            share: did(1),
            members: vec![ShareMember {
                member: did(2),
                device: dp(3),
                name: "carol".into(),
                role: Role::Admin,
                invite: None,
            }],
            history: HistoryMode::FromJoin,
            baseline: [4; 32],
            rotate: Some(rotate()),
            pending_rewrap: vec![[5; 32]],
            history_links: vec![],
            grants: vec![],
            basis: gr(6),
        },
        TeamOp::ShareMemberRemove {
            share: did(1),
            member: did(2),
            cuts: vec![cut(3)],
            basis: gr(4),
        },
        TeamOp::SpacePolicySet {
            share: did(1),
            allow: vec!["tunnels".into(), "sftp".into()],
            basis: gr(2),
        },
        TeamOp::TeamPolicySet {
            min_format: Some(2),
            admin_cosign_k: Some(2),
            basis: gr(3),
        },
    ]
}

fn identity(n: u8) -> DeviceIdentity {
    DeviceIdentity::from_seed(&[n; 32], "sshub/team/test/v1")
}

fn op_with(body: OpBody, domain: Option<[u8; 8]>) -> Op {
    let id = identity(1);
    let mut op = Op {
        device_id: id.public().device_id(),
        seq: 1,
        lamport: 1,
        prev_hash: [0; 32],
        timestamp: 1_893_452_400,
        epoch: 0,
        domain,
        alg: ALG_CURRENT,
        body,
        signature: [0; 64],
    };
    op.signature = id.sign(&op.canonical_bytes());
    op
}

fn body_text(t: &TeamOp) -> String {
    let mut b = Vec::new();
    canonical::encode(t, &mut b);
    String::from_utf8(b).unwrap()
}

#[test]
fn team_op_roundtrip_every_variant() {
    let ops = all_variants();
    let kinds: std::collections::BTreeSet<_> = ops.iter().map(|o| o.kind()).collect();
    assert_eq!(ops.len(), 23);
    assert_eq!(kinds.len(), 23, "one op per variant");
    for t in ops {
        let op = op_with(OpBody::Team(t.clone()), Some([7; 8]));
        let bytes = op.canonical_bytes();
        let back = Op::from_canonical(&bytes, op.signature).unwrap();
        assert_eq!(back, op, "{}", t.kind());
        assert_eq!(back.canonical_bytes(), bytes, "{}", t.kind());
        assert!(back.verify(&identity(1).public().ed25519_pub));
        // the inner codec alone
        let text = body_text(&t);
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(canonical::decode(&v).unwrap(), t);
        assert!(text.starts_with(&format!("{{\"{}\":{{", t.kind())));
    }
}

#[test]
fn hand_written_vectors_match_the_encoder() {
    let file = read_vec("ops.json");
    let list = file["vectors"].as_array().unwrap();
    assert_eq!(list.len(), 5);
    // The hand-written inputs differ from the sample set; rebuild them from the file's meta note.
    let want = |id: &str| -> String {
        list.iter().find(|v| v["id"] == id).unwrap()["canonical"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let g = GrantRef {
        op: [4; 32],
        device: "0011223344556677".into(),
    };
    let cases = [
        (
            "RecoveryReject",
            TeamOp::RecoveryReject {
                cut_hash: [0xab; 32],
            },
        ),
        (
            "HostPin",
            TeamOp::HostPin {
                host_uid: [1; 16],
                fp: [2; 32],
            },
        ),
        (
            "OwnerTransferCancel",
            TeamOp::OwnerTransferCancel { propose: [3; 32] },
        ),
        (
            "InviteRevoke",
            TeamOp::InviteRevoke {
                invite: DomainId([0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]),
            },
        ),
        (
            "TeamPolicySet",
            TeamOp::TeamPolicySet {
                min_format: Some(2),
                admin_cosign_k: None,
                basis: g,
            },
        ),
    ];
    for (id, t) in cases {
        assert_eq!(body_text(&t), want(id), "{id}");
    }
}

#[test]
fn team_op_field_order_vectors() {
    // Field order per variant, written from the plan section 3.2 text.
    let order: &[(&str, &[&str])] = &[
        (
            "TeamCreate",
            &[
                "team",
                "nonce",
                "name",
                "preset",
                "k",
                "min_format",
                "owner",
                "relay",
                "hub",
            ],
        ),
        (
            "MemberAdd",
            &[
                "member", "device", "name", "role", "invite", "spaces", "basis",
            ],
        ),
        ("MemberRemove", &["member", "cuts", "basis"]),
        (
            "MemberRoleSet",
            &[
                "member",
                "role",
                "devices",
                "target_basis",
                "target_role_basis",
                "basis",
            ],
        ),
        (
            "MemberDeviceAdd",
            &["member", "device", "name", "via_recovery", "basis"],
        ),
        (
            "MemberRecoveryRegister",
            &["member", "recovery", "argon2", "basis"],
        ),
        (
            "MemberRecoveryReplace",
            &["member", "recovery", "argon2", "basis"],
        ),
        ("RecoveryReject", &["cut_hash"]),
        ("HostPin", &["host_uid", "fp"]),
        ("ExposureAck", &["removal", "cred_ids", "reason", "basis"]),
        ("OwnerTransfer", &["new_owner", "basis"]),
        (
            "OwnerTransferPropose",
            &["new_owner", "owner_seen", "basis"],
        ),
        ("OwnerTransferConfirm", &["propose", "basis"]),
        ("OwnerTransferCancel", &["propose"]),
        (
            "InviteCreate",
            &[
                "invite",
                "approver",
                "role",
                "spaces",
                "for_member",
                "expiry",
                "ssh_pub",
                "label",
                "basis",
            ],
        ),
        ("InviteRevoke", &["invite"]),
        ("HubKey", &["hub", "relay", "basis"]),
        (
            "ShareCreate",
            &[
                "share", "nonce", "name", "creds", "relay", "creator", "basis",
            ],
        ),
        ("ShareCredsEnable", &["share", "rotate", "basis"]),
        (
            "ShareMemberAdd",
            &[
                "share",
                "members",
                "history",
                "baseline",
                "rotate",
                "pending_rewrap",
                "history_links",
                "grants",
                "basis",
            ],
        ),
        ("ShareMemberRemove", &["share", "member", "cuts", "basis"]),
        ("SpacePolicySet", &["share", "allow", "basis"]),
        ("TeamPolicySet", &["min_format", "admin_cosign_k", "basis"]),
    ];
    let mut vectors = Vec::new();
    for t in all_variants() {
        let text = body_text(&t);
        let fields = order.iter().find(|(k, _)| *k == t.kind()).unwrap().1;
        // top-level keys of the variant object, in byte order
        let inner = &text[t.kind().len() + 5..text.len() - 2];
        let mut at = 0;
        for f in fields {
            let key = format!("\"{f}\":");
            let pos = inner[at..]
                .find(&key)
                .unwrap_or_else(|| panic!("{} lacks {f} after byte {at}: {text}", t.kind()));
            at += pos + key.len();
        }
        vectors.push(json!({"id": t.kind(), "canonical": text}));
    }
    let doc = json!({
        "meta": {"note": "Generated team op bodies, one per variant (the part after {\"Team\":). Field order is checked against the plan text by team::tests::team_op_field_order_vectors.",
                 "regenerate": "SSHUB_EMIT_VECTORS=1 cargo test -p sshub-sync-proto team::"},
        "vectors": vectors,
    });
    emit("all-variants.json", &doc);
    assert_eq!(read_vec("all-variants.json"), doc, "team vectors are stale");
}

#[test]
fn unknown_team_variant_is_decode_error() {
    let v: Value = serde_json::from_str(r#"{"TeamFuture":{"x":1}}"#).unwrap();
    let e = canonical::decode(&v).unwrap_err().to_string();
    assert!(e.contains("unknown team op TeamFuture"), "{e}");
    let two: Value =
        serde_json::from_str(r#"{"InviteRevoke":{"invite":"0011223344556677"},"X":{}}"#).unwrap();
    assert!(canonical::decode(&two).is_err());
    // the same refusal reaches the op decoder
    let op = op_with(
        OpBody::Team(TeamOp::InviteRevoke { invite: did(1) }),
        Some([1; 8]),
    );
    let bytes = String::from_utf8(op.canonical_bytes())
        .unwrap()
        .replace("InviteRevoke", "TeamFuture")
        .into_bytes();
    assert!(Op::from_canonical(&bytes, op.signature).is_err());
}

#[test]
fn op_without_domain_bytes_unchanged() {
    let file = read_vec("../op/ops.json");
    let list = file["vectors"].as_array().unwrap();
    assert!(list.len() >= 30);
    for v in list {
        let bytes: Vec<u8> = {
            let h = v["canonical_hex"].as_str().unwrap();
            (0..h.len() / 2)
                .map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap())
                .collect()
        };
        let op = Op::from_canonical(&bytes, [0; 64]).unwrap();
        assert!(op.domain.is_none(), "{}", v["id"]);
        assert_eq!(encode_op(&op), bytes, "{}", v["id"]);
        assert!(!String::from_utf8_lossy(&bytes).contains("\"domain\""));
    }
}

#[test]
fn domain_in_signed_bytes() {
    let body = OpBody::Team(TeamOp::InviteRevoke { invite: did(1) });
    let a = op_with(body.clone(), Some([0xaa; 8]));
    let b = op_with(body, Some([0xbb; 8]));
    assert_ne!(a.hash(), b.hash());
    assert_ne!(a.canonical_bytes(), b.canonical_bytes());
    let pubkey = identity(1).public().ed25519_pub;
    assert!(a.verify(&pubkey));
    // A's signature on B's bytes (cross-domain replay) fails.
    let mut replay = b.clone();
    replay.signature = a.signature;
    assert!(!replay.verify(&pubkey));
    // domain sits between epoch and alg
    let text = String::from_utf8(a.canonical_bytes()).unwrap();
    let e = text.find("\"epoch\":0,").unwrap();
    assert!(text[e..].starts_with("\"epoch\":0,\"domain\":\"aaaaaaaaaaaaaaaa\",\"alg\""));
    assert!(text.find("\"alg\"").unwrap() > text.find("\"domain\"").unwrap());
}

#[test]
fn old_decoder_refuses_stamped_op() {
    // A decoder built without the `domain` key reads every field it knows and re-encodes without
    // it; the strict canonical check then sees different bytes and refuses.
    let op = op_with(
        OpBody::Team(TeamOp::InviteRevoke { invite: did(1) }),
        Some([3; 8]),
    );
    let stamped = op.canonical_bytes();
    let mut old_view = Op::from_canonical(&stamped, op.signature).unwrap();
    old_view.domain = None;
    assert_ne!(encode_op(&old_view), stamped);
    // and the new decoder refuses `domain` anywhere but between epoch and alg
    let text = String::from_utf8(stamped).unwrap();
    let moved = text
        .replace(",\"domain\":\"0303030303030303\"", "")
        .replacen(
            "{\"device_id\"",
            "{\"domain\":\"0303030303030303\",\"device_id\"",
            1,
        );
    assert!(Op::from_canonical(moved.as_bytes(), op.signature).is_err());
    // a malformed domain is a decode error
    let bad = text.replace("0303030303030303", "0303");
    assert!(Op::from_canonical(bad.as_bytes(), op.signature).is_err());
}

#[test]
fn team_body_tier_is_green() {
    for t in all_variants() {
        let op = op_with(OpBody::Team(t.clone()), Some([1; 8]));
        assert_eq!(body_tier(&op.body), OpTier::Green, "{}", t.kind());
        assert_eq!(op.tier(), OpTier::Green);
    }
}

#[test]
fn ids_derivations_vectors() {
    let owner = [0x11u8; 32];
    let nonce = [0x22u8; 16];
    let team = ids::team_id(&owner, &nonce);
    let share = ids::share_id(&team, &[0x33; 16]);
    let member = ids::member_id(&team, &[0x44; 32]);
    let dev = device_id_of(&[0x55; 32]);
    let uid = ids::creator_uid(&dev, 9).unwrap();
    let doc = json!({
        "meta": {"note": "Regression vectors of the id derivations (plan 3.2): BLAKE3 of the domain-separated preimage, first 8 bytes. Device ids enter a preimage as their 8 decoded bytes.",
                 "regenerate": "SSHUB_EMIT_VECTORS=1 cargo test -p sshub-sync-proto team::"},
        "vectors": [
            {"id": "team", "owner_ed25519": hex(&owner), "nonce": hex(&nonce), "out": team.hex()},
            {"id": "share", "team": team.hex(), "nonce": hex(&[0x33; 16]), "out": share.hex()},
            {"id": "member", "team": team.hex(), "first_device_ed25519": hex(&[0x44; 32]), "out": member.hex()},
            {"id": "uid_tag", "device": dev, "out": hex(&ids::uid_tag(&dev).unwrap())},
            {"id": "creator_uid", "device": dev, "seq": 9, "out": hex(&uid)},
        ],
    });
    emit("ids.json", &doc);
    assert_eq!(read_vec("ids.json"), doc, "ids vectors are stale");
    // properties the vectors cannot show
    assert_ne!(team, ids::team_id(&owner, &[0x23; 16]));
    assert_ne!(team, ids::team_id(&[0x12; 32], &nonce));
    assert_ne!(share, team);
    assert_eq!(&uid[..8], &ids::uid_tag(&dev).unwrap());
    assert!(ids::uid_derives_from(&uid, &dev, 9));
    assert!(!ids::uid_derives_from(&uid, &dev, 10));
    assert!(!ids::uid_derives_from(&uid, &device_id_of(&[0x56; 32]), 9));
    assert!(ids::uid_tag_matches(&uid, &dev));
    assert!(ids::creator_uid(&"zz".to_string(), 1).is_err());
}

#[test]
fn domain_id_parse_is_strict() {
    assert_eq!(
        DomainId::parse("0011223344556677").unwrap().hex(),
        "0011223344556677"
    );
    for bad in [
        "",
        "0011223344556",
        "0011223344556677aa",
        "00112233445566ZZ",
        "0011223344556A77",
        "../etc/passwd0000",
    ] {
        assert!(DomainId::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn static_rules_refuse_what_the_design_lists() {
    use crate::oplog::{HostFields, IdentityFields};
    use crate::uid::{DEFAULT_IDENTITY_UID, FAVORITES_GROUP_UID};
    let host = |f: HostFields| OpBody::HostUpsert {
        host_uid: [1; 16],
        fields: f,
    };
    let ok = HostFields {
        name: Some("web1".into()),
        address: Some("web1.example".into()),
        ..Default::default()
    };
    assert_eq!(static_rules::check_share_content(&host(ok.clone())), Ok(()));
    for (f, why) in [
        (
            HostFields {
                secret_lookup: Some(None),
                ..ok.clone()
            },
            "local-only-field",
        ),
        (
            HostFields {
                has_password: Some(false),
                ..ok.clone()
            },
            "local-only-field",
        ),
        (
            HostFields {
                favorite: Some(true),
                ..ok.clone()
            },
            "local-only-field",
        ),
        (
            HostFields {
                name: Some("a/b".into()),
                ..ok.clone()
            },
            "name",
        ),
        (
            HostFields {
                name: Some("a@b".into()),
                ..ok.clone()
            },
            "name",
        ),
        (
            HostFields {
                name: Some(String::new()),
                ..ok.clone()
            },
            "name",
        ),
        (
            HostFields {
                group_uids: Some(vec![[2; 16], FAVORITES_GROUP_UID]),
                ..ok.clone()
            },
            "favorites",
        ),
    ] {
        assert_eq!(static_rules::check_share_content(&host(f)), Err(why));
    }
    let ident = |uid, f| OpBody::IdentityUpsert {
        identity_uid: uid,
        fields: f,
    };
    assert_eq!(
        static_rules::check_share_content(&ident(DEFAULT_IDENTITY_UID, IdentityFields::default())),
        Err("seeded-identity")
    );
    assert_eq!(
        static_rules::check_share_content(&ident(
            [5; 16],
            IdentityFields {
                has_password: Some(true),
                ..Default::default()
            }
        )),
        Err("local-only-field")
    );
    assert_eq!(
        static_rules::check_share_content(&ident([5; 16], IdentityFields::default())),
        Ok(())
    );
}

#[test]
fn check_op_enforces_shape_limits_and_stage_rules() {
    let create = |name: &str, team| TeamOp::TeamCreate {
        team,
        nonce: [2; 16],
        name: name.into(),
        preset: Preset::Small,
        k: 1,
        min_format: 1,
        owner: Dev {
            member: did(1),
            device: dp(3),
            name: "o".into(),
        },
        relay: dp(4),
        hub: hub(false),
    };
    let right = ids::team_id(&dp(3).ed25519_pub, &[2; 16]);
    assert_eq!(static_rules::check_op(&create("Acme", right)), Ok(()));
    assert_eq!(static_rules::check_op(&create("A/cme", right)), Err("name"));
    assert_eq!(
        static_rules::check_op(&create("Acme", did(9))),
        Err("team-id")
    );
    let ops = all_variants();
    let pick = |k: &str| ops.iter().find(|o| o.kind() == k).unwrap().clone();
    assert_eq!(
        static_rules::check_op(&pick("ShareCredsEnable")),
        Err("creds-later")
    );
    let mut sc = pick("ShareCreate");
    assert_eq!(static_rules::check_op(&sc), Ok(()));
    if let TeamOp::ShareCreate { creds, name, .. } = &mut sc {
        *creds = CredsMode::Sealed;
        assert_eq!(
            static_rules::check_op(&TeamOp::ShareCreate {
                share: did(1),
                nonce: [0; 16],
                name: name.clone(),
                creds: *creds,
                relay: dp(1),
                creator: Dev {
                    member: did(1),
                    device: dp(1),
                    name: "x".into()
                },
                basis: gr(1)
            }),
            Err("creds-later")
        );
    }
    let mut rs = pick("MemberRoleSet");
    if let TeamOp::MemberRoleSet { devices, .. } = &mut rs {
        devices.clear();
    }
    assert_eq!(static_rules::check_op(&rs), Err("devices"));
    let mut sa = pick("ShareMemberAdd");
    if let TeamOp::ShareMemberAdd { members, .. } = &mut sa {
        members.clear();
    }
    assert_eq!(static_rules::check_op(&sa), Err("members"));
}

#[test]
fn ed25519_seed_round_trips_to_the_same_public_key() {
    let id = identity(7);
    let seed = id.ed25519_seed();
    let sk = ed25519_dalek::SigningKey::from_bytes(&seed);
    assert_eq!(sk.verifying_key().to_bytes(), id.public().ed25519_pub);
    assert_ne!(*seed, [0u8; 32]);
}
