#[cfg(not(feature = "team-test-forger"))]
#[test]
fn forger_off_by_default() {
    const { assert!(!cfg!(feature = "team-test-forger")) };
}

#[cfg(feature = "team-test-forger")]
fn test_paths(root: &std::path::Path) -> crate::profile::ProfilePaths {
    crate::profile::ProfilePaths {
        data_root: root.to_path_buf(),
        id: "p1".into(),
        name: "test".into(),
        root: root.to_path_buf(),
        config_file: root.join("config.toml"),
        ssh_config: root.join("ssh_config"),
        compat: false,
    }
}

/// key file -> `sign` with `signer: {file}` (no db, explicit tip) -> the signature verifies under the key's public half.
#[cfg(feature = "team-test-forger")]
#[test]
fn forger_key_sign_roundtrip() {
    use crate::sync::crypto::DeviceIdentity;
    use crate::sync::oplog::canonical::{b64_decode, decode_op};
    use crate::team::forger::{key_file_json, main_forge};

    let dir = tempfile::tempdir().unwrap();
    let id = DeviceIdentity::generate();
    let key = dir.path().join("dev.key");
    std::fs::write(&key, key_file_json(&id).to_string()).unwrap();
    let out = dir.path().join("op.json");
    let spec = serde_json::json!({
        "signer": {"file": key}, "domain": "0123456789abcdef", "seq": null, "lamport": null, "prev": null,
        "epoch": 0, "ts": 1_700_000_000, "db": null,
        "tip": {"seq": 4, "hash": "11".repeat(32), "lamport": 9},
        "body": {"HostDelete": {"host_uid": "00112233445566778899aabbccddeeff"}},
    });
    let spec_path = dir.path().join("spec.json");
    std::fs::write(&spec_path, spec.to_string()).unwrap();
    let args = [
        spec_path.to_str().unwrap().to_string(),
        "--out".into(),
        out.to_str().unwrap().to_string(),
    ];
    assert_eq!(
        main_forge(
            &test_paths(dir.path()),
            &[&["sign".to_string()][..], &args[..]].concat()
        )
        .unwrap(),
        0
    );

    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let canonical = b64_decode(v["canonical"].as_str().unwrap()).unwrap();
    let sig: [u8; 64] = hex::decode(v["signature"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let op = decode_op(&canonical, sig).unwrap();
    assert!(op.verify(&id.public().ed25519_pub));
    assert_eq!((op.seq, op.lamport, op.prev_hash), (5, 10, [0x11; 32]));
    assert_eq!(v["device"], id.public().device_id());
    assert_eq!(v["op_hash"], hex::encode(op.hash()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

/// A `HubKey` body (field order hub{address,ssh_fp,generation,prev}, relay{ed25519_pub,x25519_pub,mlkem_pub},
/// basis{op,device}) decodes as a canonical op and signs.
#[cfg(feature = "team-test-forger")]
#[test]
fn forger_signs_hubkey_body() {
    use crate::sync::crypto::DeviceIdentity;
    use crate::sync::oplog::canonical::{b64_decode, b64_encode, decode_op};
    use crate::team::forger::{key_file_json, main_forge};

    let dir = tempfile::tempdir().unwrap();
    let id = DeviceIdentity::generate();
    let relay = DeviceIdentity::generate().public();
    let key = dir.path().join("dev.key");
    std::fs::write(&key, key_file_json(&id).to_string()).unwrap();
    let out = dir.path().join("op.json");
    let body = format!(
        r#"{{"Team":{{"HubKey":{{"hub":{{"address":"hub.example:22","ssh_fp":"{}","generation":2,"prev":"{}"}},"relay":{{"ed25519_pub":"{}","x25519_pub":"{}","mlkem_pub":"{}"}},"basis":{{"op":"{}","device":"0123456789abcdef"}}}}}}}}"#,
        "aa".repeat(32),
        "bb".repeat(32),
        hex::encode(relay.ed25519_pub),
        hex::encode(relay.x25519_pub),
        b64_encode(&relay.mlkem_pub),
        "cc".repeat(32)
    );
    let spec = format!(
        r#"{{"signer":{{"file":{}}},"domain":"0123456789abcdef","seq":1,"lamport":1,"prev":null,"epoch":0,"ts":1700000000,"body":{body}}}"#,
        serde_json::to_string(&key).unwrap()
    );
    let spec_path = dir.path().join("spec.json");
    std::fs::write(&spec_path, spec).unwrap();
    let args = [
        "sign".to_string(),
        spec_path.to_str().unwrap().into(),
        "--out".into(),
        out.to_str().unwrap().into(),
    ];
    assert_eq!(main_forge(&test_paths(dir.path()), &args).unwrap(), 0);
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let canonical = b64_decode(v["canonical"].as_str().unwrap()).unwrap();
    let sig: [u8; 64] = hex::decode(v["signature"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    assert!(decode_op(&canonical, sig)
        .unwrap()
        .verify(&id.public().ed25519_pub));
}

/// `seen` signs a record that `verify_record` accepts, and a tampered counter does not verify.
#[cfg(feature = "team-test-forger")]
#[test]
fn forger_seen_record_verifies() {
    use crate::sync::crypto::DeviceIdentity;
    use crate::sync::protocol::WireSeen;
    use crate::team::forger::{key_file_json, main_forge};
    use crate::team::seen::verify_record;
    use sshub_sync_proto::team::DomainId;

    let dir = tempfile::tempdir().unwrap();
    let id = DeviceIdentity::generate();
    let key = dir.path().join("dev.key");
    std::fs::write(&key, key_file_json(&id).to_string()).unwrap();
    let out = dir.path().join("seen.json");
    let spec = serde_json::json!({
        "signer": {"file": key}, "domain": "0123456789abcdef", "counter": 3, "ts": 1_700_000_000,
        "heads": [{"device": "00112233445566ff", "seq": 4, "prefix": "aabbccddeeff0011"}],
    });
    let spec_path = dir.path().join("spec.json");
    std::fs::write(&spec_path, spec.to_string()).unwrap();
    let args = [
        "seen".to_string(),
        spec_path.to_str().unwrap().into(),
        "--out".into(),
        out.to_str().unwrap().into(),
    ];
    assert_eq!(main_forge(&test_paths(dir.path()), &args).unwrap(), 0);
    let mut rec: WireSeen = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let dom = DomainId::parse("0123456789abcdef").unwrap();
    assert_eq!((rec.counter, rec.ts), (3, 1_700_000_000));
    assert!(verify_record(&dom, &id.public().ed25519_pub, &rec));
    rec.counter = 2;
    assert!(!verify_record(&dom, &id.public().ed25519_pub, &rec));
}
