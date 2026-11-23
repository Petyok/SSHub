//! `team::connect`: what may be sent, and the argv a shared host gets.

use std::os::unix::fs::PermissionsExt;

use sshub_sync_proto::team::{DomainId, TeamId};

use crate::team::connect::{argv, decide, decide_remembered, may_send, Decision};
use crate::team::view::{SharedHost, SharedHostFields};

fn host(f: impl FnOnce(&mut SharedHostFields)) -> SharedHost {
    let mut fields = SharedHostFields {
        address: "db1.example.org".into(),
        port: None,
        username: Some("deploy".into()),
        proxy_jump: None,
        forward_agent: None,
        remote_command: None,
        transport: None,
        environment: None,
        tags: Vec::new(),
        notes: None,
        os_icon: None,
        label: None,
        pin: None,
    };
    f(&mut fields);
    SharedHost {
        team: TeamId::parse("00112233445566aa").unwrap(),
        share: DomainId::parse("00112233445566bb").unwrap(),
        host_uid: [7u8; 16],
        space_name: "ops".into(),
        name: "db1".into(),
        fields,
        added_by: "Maria".into(),
        first_seen: 1_700_000_000,
    }
}

fn pinned(f: impl FnOnce(&mut SharedHostFields)) -> SharedHost {
    host(|x| {
        x.pin = Some([0x42; 32]);
        f(x)
    })
}

fn has_pair(argv: &[String], a: &str, b: &str) -> bool {
    argv.windows(2).any(|w| w[0] == a && w[1] == b)
}

fn option_value<'a>(argv: &'a [String], key: &str) -> Option<&'a str> {
    argv.windows(2)
        .find(|w| w[0] == "-o" && w[1].starts_with(&format!("{key}=")))
        .map(|w| &w[1][key.len() + 1..])
}

#[test]
fn decide_plain_ssh_is_send() {
    assert_eq!(decide(&pinned(|_| {})), Decision::Send);
}

#[test]
fn decide_first_use_prompts_without_pin() {
    let h = host(|_| {});
    match decide(&h) {
        Decision::PromptFirstUse(p) => {
            assert_eq!(p.host, "ops/db1");
            assert_eq!(p.added_by, "Maria");
            assert_eq!(p.first_seen, 1_700_000_000);
            assert_eq!(p.fingerprint, None);
        }
        other => panic!("expected the first-use prompt, got {other:?}"),
    }
    // Stage 1 spaces hold no passwords: the binding prompt never appears.
    assert!(!matches!(decide(&h), Decision::PromptBinding(_)));
    // A remembered yes lives with the caller and turns the prompt into Send.
    assert_eq!(decide_remembered(&h, true), Decision::Send);
    assert!(matches!(
        decide_remembered(&h, false),
        Decision::PromptFirstUse(_)
    ));
}

#[test]
fn argv_forces_forward_agent_no() {
    let a = argv(&host(|_| {}));
    assert!(has_pair(&a, "-o", "ForwardAgent=no"), "{a:?}");
    assert!(!a.iter().any(|x| x == "ForwardAgent=yes"));
    // An approved effective yes is the only way to turn it on.
    let a = argv(&host(|x| x.forward_agent = Some(true)));
    assert!(has_pair(&a, "-o", "ForwardAgent=yes"), "{a:?}");
    let a = argv(&host(|x| x.forward_agent = Some(false)));
    assert!(has_pair(&a, "-o", "ForwardAgent=no"), "{a:?}");
}

#[test]
fn argv_pin_uses_temp_known_hosts_strict() {
    let a = argv(&pinned(|x| x.port = Some(2222)));
    assert_eq!(option_value(&a, "StrictHostKeyChecking"), Some("yes"));
    let path = option_value(&a, "UserKnownHostsFile").expect("known_hosts option");
    let meta = std::fs::metadata(path).expect("the temp known_hosts exists");
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let text = std::fs::read_to_string(path).unwrap();
    let line = crate::team::connect::known_hosts_line("db1.example.org", Some(2222), &[0x42; 32]);
    assert_eq!(text, line);
    assert!(text.starts_with("[db1.example.org]:2222 ssh-ed25519 "));
    // The blob is the ssh wire form: "ssh-ed25519" then the 32 key bytes.
    use base64::Engine;
    let blob = base64::engine::general_purpose::STANDARD
        .decode(text.trim_end().rsplit(' ').next().unwrap())
        .unwrap();
    assert_eq!(&blob[..4], &11u32.to_be_bytes());
    assert_eq!(&blob[4..15], b"ssh-ed25519");
    assert_eq!(&blob[15..19], &32u32.to_be_bytes());
    assert_eq!(&blob[19..], &[0x42; 32]);
    std::fs::remove_file(path).unwrap();

    // Without a pin there is no known_hosts override at all.
    let a = argv(&host(|_| {}));
    assert_eq!(option_value(&a, "UserKnownHostsFile"), None);
}

#[test]
fn keep_login_shell_only_with_approved_remote_command() {
    let a = argv(&host(|x| x.remote_command = Some("sudo su".into())));
    let n = a.len();
    assert_eq!(a[n - 2], "--");
    assert_eq!(a[n - 1], "sudo su\nexec \"$SHELL\" -l");
    // The target sits right before the separator, the jump before the target.
    assert_eq!(a[n - 3], "deploy@db1.example.org");

    for none in [None, Some(String::new())] {
        let a = argv(&host(|x| x.remote_command = none.clone()));
        assert!(!a.iter().any(|x| x == "--"), "{a:?}");
        assert!(!a.iter().any(|x| x.contains("exec \"$SHELL\"")), "{a:?}");
        assert_eq!(a.last().unwrap(), "deploy@db1.example.org");
    }

    let a = argv(&host(|x| {
        x.remote_command = Some("top".into());
        x.proxy_jump = Some("bastion.example.org".into());
    }));
    let at = a.iter().position(|x| x == "-J").expect("jump option");
    assert_eq!(a[at + 1], "bastion.example.org");
    assert_eq!(a[a.len() - 3], "deploy@db1.example.org");
}

#[test]
fn non_prompting_frontend_does_not_send() {
    let first_use = decide(&host(|_| {}));
    assert!(!may_send(&first_use, false));
    // Even a front end that can prompt does not send before the answer.
    assert!(!may_send(&first_use, true));
    assert!(may_send(&Decision::Send, false));
    assert!(may_send(&Decision::Send, true));
}

#[test]
fn argv_never_has_share_net_or_password_args() {
    let h = pinned(|x| {
        x.remote_command = Some("uptime".into());
        x.proxy_jump = Some("bastion.example.org".into());
    });
    let a = argv(&h);
    let share = crate::session::share_net::ssh_args("localhost:1");
    for s in share.iter().filter(|s| *s != "-o") {
        assert!(!a.contains(s), "share-net argument {s} leaked into {a:?}");
    }
    assert!(
        !a.iter().any(|x| x.starts_with("PermitRemoteOpen")),
        "{a:?}"
    );
    for flag in ["-R", "-D", "-F"] {
        assert!(!a.iter().any(|x| x == flag), "{flag} found in {a:?}");
    }
    for bad in [
        "SSH_ASKPASS",
        "BatchMode=no",
        "PreferredAuthentications=password",
    ] {
        assert!(!a.iter().any(|x| x.contains(bad)), "{bad} found in {a:?}");
    }
    assert_eq!(a[0], "ssh");
    if let Some(p) = option_value(&a, "UserKnownHostsFile") {
        std::fs::remove_file(p).unwrap();
    }
}

#[test]
fn fingerprint_is_sha256_of_the_ssh_blob_unpadded() {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    let pin = [0x42u8; 32];
    let line = crate::team::connect::known_hosts_line("h", None, &pin);
    let blob = base64::engine::general_purpose::STANDARD
        .decode(line.trim_end().rsplit(' ').next().unwrap())
        .unwrap();
    let want = format!(
        "SHA256:{}",
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(blob))
    );
    assert_eq!(crate::team::connect::fingerprint(&pin), want);
    assert!(!want.ends_with('='));
}
