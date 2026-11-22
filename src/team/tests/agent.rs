//! The private agent, the hardened argv and the ssh runner (plan H3).

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::sync::client::TransportError;
use crate::sync::crypto::DeviceIdentity;
use crate::sync::transport::Limits;
use crate::team::agent::{
    ed25519_openssh_private, hardened_argv, identity_from_seed, run_ssh, with_key_in, AgentEnv,
    Tools,
};

const HELPER_ENV: &str = "SSHUB_TEST_AGENT_HELPER";

fn script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Stand-ins for ssh-agent and ssh-add that record what they are given under `<root>/rec`, a
/// directory the key scan does not cover. The agent writes its pid, makes the socket file and
/// waits; ssh-add records its arguments and its stdin.
fn fake_tools(root: &Path) -> Tools {
    let rec = root.join("rec");
    let run = root.join("run");
    std::fs::create_dir_all(&rec).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    script(
        &bin.join("ssh-agent"),
        &format!(
            "#!/bin/sh\necho $$ > '{rec}/agent.pid'\n: > \"$3\"\nexec sleep 300\n",
            rec = rec.display()
        ),
    );
    script(
        &bin.join("ssh-add"),
        &format!(
            "#!/bin/sh\necho \"$@\" > '{rec}/add.args'\ncat > '{rec}/stdin.bin'\n",
            rec = rec.display()
        ),
    );
    Tools {
        agent: bin.join("ssh-agent"),
        add: bin.join("ssh-add"),
        runtime: Some(run),
    }
}

fn on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            files_under(&p, out);
        } else if p.is_file() {
            out.push(p); // sockets and fifos hold no bytes to scan
        }
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// No file under `dir` holds the key in any form this code could write it.
fn assert_no_key(dir: &Path, key: &DeviceIdentity) {
    let seed = key.ed25519_seed();
    let pem = ed25519_openssh_private(&seed);
    let needles: Vec<Vec<u8>> = vec![
        seed.to_vec(),
        hex::encode(*seed).into_bytes(),
        pem.clone(),
        b"OPENSSH PRIVATE KEY".to_vec(),
    ];
    let mut files = Vec::new();
    files_under(dir, &mut files);
    for f in files {
        let bytes = std::fs::read(&f).unwrap();
        for n in &needles {
            assert!(!contains(&bytes, n), "key bytes in {}", f.display());
        }
    }
}

/// Whether the process group `pid` has no member left.
fn group_gone(pid: i32) -> bool {
    // SAFETY: signal 0 only probes for existence.
    let rc = unsafe { libc::kill(-pid, 0) };
    if rc == 0 {
        // A killed leader nobody has reaped yet (no init in a container) is a zombie, not alive.
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        return stat
            .rsplit(')')
            .next()
            .is_some_and(|t| t.trim_start().starts_with('Z'));
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn wait_group_gone(pid: i32) -> bool {
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        if group_gone(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn agent_pid(root: &Path) -> i32 {
    std::fs::read_to_string(root.join("rec/agent.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[test]
fn agent_key_never_on_disk() {
    let root = tempfile::tempdir().unwrap();
    let key = DeviceIdentity::generate();
    let real = on_path("ssh-agent") && on_path("ssh-add");
    let tools = if real {
        let run = root.path().join("run");
        std::fs::create_dir_all(&run).unwrap();
        Tools {
            agent: "ssh-agent".into(),
            add: "ssh-add".into(),
            runtime: Some(run),
        }
    } else {
        fake_tools(root.path())
    };
    let run = tools.runtime.clone().unwrap();

    let seen_dir = with_key_in(&key, &tools, |env: &AgentEnv| {
        // While the key is loaded: private directory, socket there, nothing of the key on disk.
        let mode = std::fs::metadata(&env.dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert!(env.dir.starts_with(&run) && env.sock.starts_with(&env.dir));
        assert!(env.sock.exists());
        assert_no_key(&run, &key);
        let line = std::fs::read_to_string(&env.pub_file).unwrap();
        assert!(line.starts_with("ssh-ed25519 "), "{line}");
        if real {
            // The agent really holds our key, which only reached it over stdin.
            let out = Command::new("ssh-add")
                .arg("-L")
                .env("SSH_AUTH_SOCK", &env.sock)
                .output()
                .unwrap();
            let listed = String::from_utf8_lossy(&out.stdout).to_string();
            let field = |s: &str| s.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
            assert_eq!(field(&listed), field(&line), "ssh-add -L: {listed}");
        } else {
            let rec = root.path().join("rec");
            let stdin = std::fs::read(rec.join("stdin.bin")).unwrap();
            assert_eq!(stdin, ed25519_openssh_private(&key.ed25519_seed()));
            let args = std::fs::read_to_string(rec.join("add.args")).unwrap();
            assert!(
                args.trim().ends_with(" -"),
                "key is read from stdin: {args}"
            );
        }
        Ok(env.dir.clone())
    })
    .unwrap();

    assert_no_key(&run, &key);
    assert!(!seen_dir.exists(), "the private directory is gone");
    assert_eq!(std::fs::read_dir(&run).unwrap().count(), 0);
    if !real {
        assert!(wait_group_gone(agent_pid(root.path())));
    }
}

#[test]
fn agent_killed_on_error_and_parent_death() {
    // On an error of the closure the agent group is gone and the error is the caller's.
    let root = tempfile::tempdir().unwrap();
    let tools = fake_tools(root.path());
    let key = DeviceIdentity::generate();
    let err = with_key_in(&key, &tools, |_| -> anyhow::Result<()> {
        assert!(!group_gone(agent_pid(root.path())), "the agent runs inside");
        anyhow::bail!("round failed")
    })
    .unwrap_err();
    assert_eq!(err.to_string(), "round failed");
    assert!(wait_group_gone(agent_pid(root.path())));
    assert_eq!(
        std::fs::read_dir(root.path().join("run")).unwrap().count(),
        0
    );

    // A panic unwinds through the guard.
    let root = tempfile::tempdir().unwrap();
    let tools = fake_tools(root.path());
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = with_key_in(&key, &tools, |_| -> anyhow::Result<()> { panic!("boom") });
    }));
    assert!(caught.is_err());
    assert!(wait_group_gone(agent_pid(root.path())));

    // The process dies without unwinding: a helper process runs `with_key_in` and is killed.
    let root = tempfile::tempdir().unwrap();
    let name = module_path!().split_once("::").unwrap().1;
    let mut helper = Command::new(std::env::current_exe().unwrap())
        .args([
            &format!("{name}::agent_parent_death_helper"),
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(HELPER_ENV, root.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let ready = root.path().join("rec/ready");
    let until = Instant::now() + Duration::from_secs(20);
    while !ready.exists() {
        assert!(Instant::now() < until, "the helper never got its agent");
        std::thread::sleep(Duration::from_millis(20));
    }
    let pid = agent_pid(root.path());
    assert!(!group_gone(pid), "the agent runs while its parent lives");
    helper.kill().unwrap();
    helper.wait().unwrap();
    assert!(wait_group_gone(pid), "the agent died with its parent");
}

/// Runs only as the child of `agent_killed_on_error_and_parent_death` (the env var names its
/// directory); in a normal run it has nothing to do.
#[test]
fn agent_parent_death_helper() {
    let Some(root) = std::env::var_os(HELPER_ENV).map(PathBuf::from) else {
        return;
    };
    let tools = fake_tools(&root);
    let key = DeviceIdentity::generate();
    let _ = with_key_in(&key, &tools, |_| {
        std::fs::write(root.join("rec/ready"), b"1")?;
        std::thread::sleep(Duration::from_secs(120));
        Ok(())
    });
}

#[test]
fn agent_fallback_tmpfs_removed() {
    let root = tempfile::tempdir().unwrap();
    let run = root.path().join("run");
    std::fs::create_dir_all(&run).unwrap();
    let tools = Tools {
        agent: root.path().join("no-such-ssh-agent"),
        add: root.path().join("no-such-ssh-add"),
        runtime: Some(run.clone()),
    };
    let key = DeviceIdentity::generate();
    let pem = ed25519_openssh_private(&key.ed25519_seed());

    let (dir, file) = with_key_in(&key, &tools, |env| {
        assert_eq!(env.sock, PathBuf::from("none"), "no agent in the downgrade");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&env.dir), 0o700);
        assert_eq!(mode(&env.pub_file), 0o600);
        assert!(env.dir.starts_with(&run));
        assert_eq!(std::fs::read(&env.pub_file).unwrap(), pem);
        Ok((env.dir.clone(), env.pub_file.clone()))
    })
    .unwrap();
    assert!(!file.exists() && !dir.exists(), "the key file is removed");
    assert_eq!(std::fs::read_dir(&run).unwrap().count(), 0);

    // An error removes it too.
    let _ = with_key_in(&key, &tools, |_| -> anyhow::Result<()> {
        anyhow::bail!("x")
    });
    assert_eq!(std::fs::read_dir(&run).unwrap().count(), 0);

    // Without a tmpfs the key is never written at all.
    let none = Tools {
        runtime: None,
        ..tools
    };
    let err = with_key_in(&key, &none, |_| Ok(())).unwrap_err();
    assert!(err.to_string().contains("tmpfs"), "{err}");
}

#[test]
fn team_ssh_argv_hardening() {
    let env = AgentEnv {
        sock: "/run/x/agent.sock".into(),
        pub_file: "/run/x/key.pub".into(),
        dir: "/run/x".into(),
        env: vec![],
    };
    let argv = hardened_argv(
        "hub.example.org:2222",
        &env,
        Path::new("/p/known_hosts"),
        "sync 0123456789abcdef",
    );
    // The plan's block, exactly and contiguous.
    let plan: Vec<&str> = [
        "-F /dev/null",
        "-o IdentitiesOnly=yes",
        "-o IdentityAgent=/run/x/agent.sock",
        "-o UserKnownHostsFile=/p/known_hosts",
        "-o StrictHostKeyChecking=yes",
        "-o BatchMode=yes",
        "-o ForwardAgent=no",
        "-o ClearAllForwardings=yes",
        "-o ControlMaster=no",
        "-o ControlPath=none",
        "-o ProxyCommand=none",
    ]
    .iter()
    .flat_map(|s| s.split(' '))
    .collect();
    assert_eq!(argv[0], "ssh");
    assert_eq!(&argv[1..1 + plan.len()], plan.as_slice());
    // Everything after it: liveness, the key file, port, user and target, the command.
    let rest: Vec<&str> = argv[1 + plan.len()..].iter().map(String::as_str).collect();
    assert_eq!(
        rest,
        [
            "-o",
            "ServerAliveInterval=5",
            "-o",
            "ServerAliveCountMax=2",
            "-o",
            "ConnectTimeout=4",
            "-i",
            "/run/x/key.pub",
            "-p",
            "2222",
            "-T",
            "hub@hub.example.org",
            "--",
            "sync 0123456789abcdef"
        ]
    );

    let v6 = hardened_argv("[::1]:2200", &env, Path::new("/k"), "c");
    assert!(v6.windows(2).any(|w| w == ["-p", "2200"]));
    assert!(v6.contains(&"hub@::1".to_string()));
    let bare = hardened_argv("hub.example.org", &env, Path::new("/k"), "c");
    assert!(bare.windows(2).any(|w| w == ["-p", "22"]));
    // The fallback downgrade names the key file and no agent.
    let fb = AgentEnv {
        sock: "none".into(),
        pub_file: "/run/x/key".into(),
        ..env
    };
    let argv = hardened_argv("h:1", &fb, Path::new("/k"), "c");
    assert!(argv.contains(&"IdentityAgent=none".to_string()));
    assert!(argv.windows(2).any(|w| w == ["-i", "/run/x/key"]));
}

#[test]
fn openssh_private_key_parses_and_matches_public() {
    if !on_path("ssh-keygen") {
        return;
    }
    let key = DeviceIdentity::generate();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("k");
    std::fs::write(&file, ed25519_openssh_private(&key.ed25519_seed())).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let out = Command::new("ssh-keygen")
        .args(["-y", "-f"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // ssh-keygen derives the public half from the private file: it must be this device's key.
    let theirs = String::from_utf8(out.stdout).unwrap();
    let pub_line = {
        let with_key = with_key_in(&key, &fake_tools(dir.path()), |env| {
            Ok(std::fs::read_to_string(&env.pub_file)?)
        })
        .unwrap();
        with_key
    };
    let field = |s: &str| s.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
    assert_eq!(field(&theirs), field(&pub_line));
}

#[test]
fn identity_from_seed_is_deterministic_and_seed_separated() {
    let a = identity_from_seed(&[1; 32]);
    assert_eq!(a.public(), identity_from_seed(&[1; 32]).public());
    assert_ne!(
        a.public().ed25519_pub,
        identity_from_seed(&[2; 32]).public().ed25519_pub
    );
    // Its own context: the same seed under another context is another key.
    assert_ne!(
        a.public().ed25519_pub,
        DeviceIdentity::from_seed(&[1; 32], "sshub/test/other")
            .public()
            .ed25519_pub
    );
    // The ssh seed of the identity is the key the door line names.
    let seed = a.ed25519_seed();
    let signing = ed25519_dalek::SigningKey::from_bytes(&seed);
    assert_eq!(signing.verifying_key().to_bytes(), a.public().ed25519_pub);
}

fn quick() -> Limits {
    Limits {
        hello: Duration::from_millis(300),
        idle: Duration::from_millis(500),
        round: Duration::from_secs(5),
    }
}

#[test]
fn run_ssh_offline_then_failed_then_ok() {
    let cancel = Arc::new(AtomicBool::new(false));
    let sh = |cmd: &str| vec!["sh".to_string(), "-c".into(), cmd.into()];

    // No hello at all: offline, and the watchdog does not leave the child behind.
    let start = Instant::now();
    let r = run_ssh(sh("exec sleep 5"), &cancel, quick(), |conn| {
        conn.recv_hello()?;
        Ok(())
    });
    assert!(matches!(r, Err(TransportError::Offline(_))), "{r:?}");
    assert!(start.elapsed() < Duration::from_secs(3));

    // A hello frame (`{}` behind its 4-byte length), then the round fails: failed, not offline.
    let hello = r"printf '\000\000\000\002{}'; sleep 1";
    let r = run_ssh::<()>(sh(hello), &cancel, quick(), |conn| {
        conn.recv_hello()?;
        anyhow::bail!("the round broke")
    });
    match r {
        Err(TransportError::Failed(reason)) => {
            assert!(reason.contains("the round broke"), "{reason}")
        }
        other => panic!("{other:?}"),
    }

    // And a good round returns its value.
    let r = run_ssh(sh(hello), &cancel, quick(), |conn| {
        conn.recv_hello()?;
        Ok(41 + 1)
    });
    assert_eq!(r.unwrap(), 42);

    // A program that cannot start is offline too.
    let r = run_ssh(vec!["/no/such/ssh".into()], &cancel, quick(), |_| Ok(()));
    assert!(matches!(r, Err(TransportError::Offline(_))));
}

#[test]
fn join_limits_let_a_joiner_wait_for_its_admin() {
    use crate::team::relay::{join_limits, JOIN_WAIT_SECS};
    // The joiner's first frame is the admin's, minutes away: the hello watchdog must outlast the wait.
    assert!(join_limits().hello >= Duration::from_secs(JOIN_WAIT_SECS));

    // A silent child that answers after the hello limit of an ordinary round is killed...
    let cancel = Arc::new(AtomicBool::new(false));
    let slow = r"sleep 1; printf '\000\000\000\002{}'";
    let sh = |cmd: &str| vec!["sh".to_string(), "-c".into(), cmd.into()];
    let short = Limits {
        hello: Duration::from_millis(300),
        idle: Duration::from_secs(5),
        round: Duration::from_secs(10),
    };
    let r = run_ssh(sh(slow), &cancel, short, |conn| {
        conn.recv()?;
        Ok(())
    });
    assert!(
        r.is_err(),
        "a hello limit shorter than the wait kills the child"
    );
    // ...and survives with a join-shaped limit (hello as long as idle), reading with `recv`, as the joiner does.
    let join_like = Limits {
        hello: Duration::from_secs(5),
        idle: Duration::from_secs(5),
        round: Duration::from_secs(10),
    };
    let r = run_ssh(sh(slow), &cancel, join_like, |conn| {
        conn.recv()?;
        Ok(())
    });
    assert!(r.is_ok(), "{r:?}");
}
