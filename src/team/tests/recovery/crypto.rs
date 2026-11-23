use crate::team::recovery::{derive, generate_phrase, mem_available_kib, read_back_words};
use sshub_sync_proto::team::DomainId;

fn ids() -> (DomainId, DomainId) {
    (
        DomainId::parse("0123456789abcdef").unwrap(),
        DomainId::parse("fedcba9876543210").unwrap(),
    )
}

fn phrase(w: &[&str]) -> Vec<String> {
    w.iter().map(|s| s.to_string()).collect()
}

/// The only allowed skip: the real 1 GiB profile cannot run on a machine with under 2 GiB free.
fn low_memory() -> bool {
    let low = mem_available_kib().is_some_and(|k| k < 2 * 1024 * 1024);
    if low {
        eprintln!("skipped: MemAvailable is below 2 GiB");
    }
    low
}

#[test]
fn recovery_derive_vector() {
    if low_memory() {
        return;
    }
    let (team, member) = ids();
    let p = phrase(&[
        "abacus",
        "abdomen",
        "abdominal",
        "abide",
        "abiding",
        "ability",
    ]);
    let got = derive(&team, &member, &p).unwrap().public().device_id();
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/team/tests/vectors/recovery-derive.json"
    );
    let Ok(text) = std::fs::read_to_string(path) else {
        panic!(
            "missing {path}: generate it by writing {{\"device_id\":\"{got}\"}} there after reviewing the derivation"
        );
    };
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["device_id"].as_str(), Some(got.as_str()));
}

#[test]
fn recovery_phrase_words_valid() {
    let p = generate_phrase();
    assert_eq!(p.len(), 6);
    let list: Vec<&str> =
        include_str!("../../../../crates/sshub-sync-proto/assets/wordlists/eff_large.txt")
            .lines()
            .collect();
    assert!(p.iter().all(|w| list.contains(&w.as_str())));
    let [a, b] = read_back_words(&p);
    assert!(a < 6 && b < 6 && a != b);
    let (team, member) = ids();
    // refused before the KDF, so no memory needed
    assert!(derive(&team, &member, &p[..5]).is_err());
    let mut bad = p.clone();
    bad[2] = "notaword".into();
    assert!(derive(&team, &member, &bad).is_err());
}
