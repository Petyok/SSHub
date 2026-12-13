use super::*;
use crate::session_transport::SessionTransport;
use crate::store::{HostSource, NewHost};

fn default_ssh_config() -> std::path::PathBuf {
    crate::ssh::openssh_default_config().unwrap().to_path_buf()
}

/// Points `app` and its tunnels at a config whose every ssh stops at
/// `ProxyCommand false`: a session or tunnel a test starts reaches no network
/// and never reads the user's own ssh config.
fn offline_ssh_config(app: &mut App) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("ssh_config");
    std::fs::write(&cfg, "Host *\n    ProxyCommand false\n").unwrap();
    app.profile = Some(crate::profile::ProfilePaths {
        data_root: dir.path().to_path_buf(),
        id: "test".into(),
        name: "dev-lab".into(),
        config_file: dir.path().join("config.toml"),
        ssh_config: cfg.clone(),
        root: dir.path().to_path_buf(),
        compat: false,
    });
    app.tunnel_manager.set_ssh_config(cfg);
    dir
}

#[test]
pub(crate) fn session_argv_uses_mosh_when_transport_set() {
    let store = test_store();
    let mut nh = NewHost::launcher("edge", "10.0.0.1");
    nh.transport = Some(SessionTransport::Mosh);
    nh.port = Some(2222);
    let managed = store.create_host(&nh).unwrap();
    let entry = HostEntry::from_managed(managed);

    let argv = session_argv_for_entry(&entry, &default_ssh_config());
    assert_eq!(argv.first().map(String::as_str), Some("mosh"));
    assert!(argv.iter().any(|a| a.starts_with("--ssh=")));
    assert!(argv.iter().any(|a| a.contains("10.0.0.1")));
}

#[test]
pub(crate) fn session_argv_stays_ssh_by_default() {
    let store = test_store();
    let managed = store
        .create_host(&NewHost::launcher("web", "example.com"))
        .unwrap();
    let entry = HostEntry::from_managed(managed);

    let argv = session_argv_for_entry(&entry, &default_ssh_config());
    assert_eq!(argv.first().map(String::as_str), Some("ssh"));
}

#[test]
pub(crate) fn an_alias_is_run_against_the_profiles_ssh_config() {
    // The profile discovered `dev-lab` in its own ssh config; key push (and
    // every other alias argv) must hand ssh that config, not ~/.ssh/config.
    let mut app = crate::app::tests::test_app(vec![("dev-lab", host("dev-lab"))]);
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("ssh_config");
    app.profile = Some(crate::profile::ProfilePaths {
        data_root: dir.path().to_path_buf(),
        id: "test".into(),
        name: "team-prod".into(),
        config_file: dir.path().join("config.toml"),
        ssh_config: cfg.clone(),
        root: dir.path().to_path_buf(),
        compat: false,
    });
    let entry = app.hosts[0].clone();
    let argv = app.ssh_argv_for_key_push(&entry, "true");
    let at = argv
        .iter()
        .position(|a| a == "-F")
        .unwrap_or_else(|| panic!("no -F in {argv:?}"));
    assert_eq!(argv[at + 1], cfg.to_string_lossy());
    assert!(at < argv.iter().position(|a| a == "dev-lab").unwrap());
}

#[test]
pub(crate) fn a_jump_hop_name_resolves_in_the_profiles_ssh_config() {
    // `hop-1` is an alias of the profile's own ssh config, not a saved host:
    // `-J hop-1` must be read there, by the session, key push and tunnels.
    let mut app = crate::app::tests::test_app(vec![]);
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("ssh_config");
    app.profile = Some(crate::profile::ProfilePaths {
        data_root: dir.path().to_path_buf(),
        id: "test".into(),
        name: "team-prod".into(),
        config_file: dir.path().join("config.toml"),
        ssh_config: cfg.clone(),
        root: dir.path().to_path_buf(),
        compat: false,
    });
    let mut nh = NewHost::launcher("dest-1", "192.0.2.5");
    nh.proxy_jump = Some("hop-1".into());
    let host = app.store().create_host(&nh).unwrap();
    app.reload_hosts().unwrap();
    let resolved = app.store().resolve_connection(&host).unwrap();
    let tunnel = crate::store::Tunnel {
        id: 1,
        host_id: Some(host.id),
        tunnel_type: crate::store::TunnelType::Local,
        local_port: 18085,
        remote_host: "localhost".into(),
        remote_port: 80,
        label: None,
        auto_connect: false,
        created_at: 0,
        updated_at: 0,
    };
    let entry = HostEntry::from_managed(host.clone());
    let cfg_arg = cfg.to_string_lossy().into_owned();
    for argv in [
        resolved_session_argv(&host, &resolved, &cfg),
        app.ssh_argv_for_key_push(&entry, "true"),
        crate::tunnel::build_tunnel_argv(&tunnel, &host, &resolved, false, &cfg).unwrap(),
    ] {
        assert!(argv.windows(2).any(|w| w == ["-J", "hop-1"]), "{argv:?}");
        assert!(
            argv.windows(2).any(|w| w[0] == "-F" && w[1] == cfg_arg),
            "{argv:?}"
        );
    }
    // mosh's inner ssh reads it too.
    let mosh = crate::store::ResolvedConnection {
        transport: SessionTransport::Mosh,
        ..resolved.clone()
    };
    let argv = resolved_session_argv(&host, &mosh, &cfg);
    let inner = argv.iter().find_map(|a| a.strip_prefix("--ssh="));
    assert!(
        inner.is_some_and(|s| s.contains(&format!("-F {cfg_arg}")) && s.contains("-J hop-1")),
        "{argv:?}"
    );
    // The default config adds nothing: ssh reads it (and the system one) anyway.
    let plain = resolved_session_argv(&host, &resolved, &default_ssh_config());
    assert!(!plain.iter().any(|a| a == "-F"), "{plain:?}");
}

#[test]
pub(crate) fn os_detection_waits_for_the_session_to_authenticate() {
    use std::time::{Duration, Instant};
    let mut app = crate::app::tests::test_app(vec![]);
    let _cfg = offline_ssh_config(&mut app);
    let (tx, rx) = std::sync::mpsc::channel();
    app.os_detect_tx = Some(tx);
    // Nothing listens on port 1: this session never authenticates.
    let mut nh = NewHost::launcher("dest-1", "127.0.0.1");
    nh.port = Some(1);
    let host = app.store().create_host(&nh).unwrap();
    app.reload_hosts().unwrap();
    let connect = |app: &mut App| {
        let entry = HostEntry::from_managed(app.store().get_host(host.id).unwrap().unwrap());
        app.connect_host_entry(entry).unwrap();
    };
    connect(&mut app);
    app.poll_authentication();
    // Before authentication the host key may still be unanswered: no probe.
    assert_eq!(app.os_detect_pending.len(), 1);
    assert!(rx.try_recv().is_err());

    // Hand the queued probe to a session that authenticates.
    let fixture = crate::session::Session::spawn(
        crate::session::SessionConfig {
            hops: Vec::new(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                "printf 'Authenticated to dest-1 using password.\\n' >&2; exec cat".into(),
            ],
            display_name: "dest-1".into(),
            meta: crate::session::SessionMeta::default(),
            pending_secret: None,
            key_push_identity: None,
            host_name: "dest-1".into(),
        },
        (24, 80),
        None,
    )
    .unwrap();
    app.os_detect_pending[0].0 = fixture.id;
    app.sessions.push(fixture);
    let deadline = Instant::now() + Duration::from_secs(3);
    let sent = loop {
        for session in &mut app.sessions {
            session.drain();
        }
        app.poll_authentication();
        if let Ok(cmd) = rx.try_recv() {
            break cmd;
        }
        assert!(Instant::now() < deadline, "the probe was never sent");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(sent.host_id, host.id);
    assert!(app.os_detect_pending.is_empty());

    // Unrecognised output is not asked again this run; a failure is.
    app.apply_os_detect(crate::osinfo::OsDetectEvent::Unrecognised { host_id: host.id })
        .unwrap();
    connect(&mut app);
    assert!(app.os_detect_pending.is_empty());
    app.apply_os_detect(crate::osinfo::OsDetectEvent::Failed { host_id: host.id })
        .unwrap();
    connect(&mut app);
    assert_eq!(app.os_detect_pending.len(), 1);

    // A session that ends before authenticating drops its probe.
    let gone = app.os_detect_pending[0].0;
    app.sessions.retain(|s| s.id != gone);
    app.poll_authentication();
    assert!(app.os_detect_pending.is_empty());
    assert!(!app.os_detect_inflight.contains(&host.id));
}

#[test]
pub(crate) fn a_queued_os_probe_follows_the_newest_session_of_its_host() {
    let mut app = crate::app::tests::test_app(vec![]);
    let _cfg = offline_ssh_config(&mut app);
    let (tx, _rx) = std::sync::mpsc::channel();
    app.os_detect_tx = Some(tx);
    // Nothing listens on port 1: neither session authenticates here, and the
    // first one's tab stays open.
    let mut nh = NewHost::launcher("dest-1", "127.0.0.1");
    nh.port = Some(1);
    let host = app.store().create_host(&nh).unwrap();
    app.reload_hosts().unwrap();
    for _ in 0..2 {
        let entry = HostEntry::from_managed(app.store().get_host(host.id).unwrap().unwrap());
        app.connect_host_entry(entry).unwrap();
    }
    assert_eq!(app.sessions.len(), 2);
    let newest = app.sessions[1].id;
    let queued: Vec<_> = app.os_detect_pending.iter().map(|(id, _)| *id).collect();
    assert_eq!(queued, vec![newest]);
    assert!(app.os_detect_inflight.contains(&host.id));
}

#[test]
pub(crate) fn legacy_host_mosh_uses_alias_argv() {
    let mut host = host("roam");
    host.hostname = Some("roam.example".into());
    let mut entry = HostEntry::new(host);
    legacy_meta(&mut entry).transport = SessionTransport::Mosh;

    let argv = session_argv_for_entry(&entry, &default_ssh_config());
    assert_eq!(argv, vec!["mosh".to_string(), "roam".to_string()]);
}

#[test]
pub(crate) fn ssh_config_managed_mosh_uses_alias() {
    let store = test_store();
    let mut nh = NewHost::launcher("cfg", "ignored");
    nh.source = HostSource::SshConfig;
    nh.transport = Some(SessionTransport::Mosh);
    let managed = store.create_host(&nh).unwrap();
    let entry = HostEntry::from_managed(managed);

    let argv = session_argv_for_entry(&entry, &default_ssh_config());
    assert_eq!(argv, vec!["mosh".to_string(), "cfg".to_string()]);
}

#[test]
pub(crate) fn mosh_managed_accept_new_when_stored_secret() {
    let store = test_store();
    let mut nh = NewHost::launcher("edge", "10.0.0.1");
    nh.transport = Some(SessionTransport::Mosh);
    nh.port = Some(2222);
    let entry = HostEntry::from_managed(store.create_host(&nh).unwrap());

    let argv =
        prepare_session_connect_argv(session_argv_for_entry(&entry, &default_ssh_config()), true);
    assert_eq!(argv.first().map(String::as_str), Some("mosh"));
    assert!(
        argv.iter()
            .any(|a| a.contains("accept-new") && a.starts_with("--ssh=")),
        "expected --ssh=… to include accept-new, got {argv:?}"
    );
}

#[test]
pub(crate) fn mosh_alias_accept_new_when_stored_secret() {
    let mut host = host("roam");
    host.hostname = Some("roam.example".into());
    let mut entry = HostEntry::new(host);
    legacy_meta(&mut entry).transport = SessionTransport::Mosh;

    let argv =
        prepare_session_connect_argv(session_argv_for_entry(&entry, &default_ssh_config()), true);
    assert_eq!(
        argv,
        vec![
            "mosh".to_string(),
            "--ssh=ssh -o StrictHostKeyChecking=accept-new".to_string(),
            "roam".to_string(),
        ]
    );
}

#[test]
pub(crate) fn mosh_skips_accept_new_without_stored_secret() {
    let store = test_store();
    let mut nh = NewHost::launcher("edge", "10.0.0.1");
    nh.transport = Some(SessionTransport::Mosh);
    let entry = HostEntry::from_managed(store.create_host(&nh).unwrap());

    let argv =
        prepare_session_connect_argv(session_argv_for_entry(&entry, &default_ssh_config()), false);
    assert!(!argv.iter().any(|a| a.contains("accept-new")));
}

#[test]
pub(crate) fn connect_argv_uses_group_inherited_values() {
    // Oracle: hand-computed argv. The host sets nothing; the group carries
    // username/port/ProxyJump/forwarding, so the connect argv must be built
    // from the resolved values — exactly this word list, in this order
    // (see `build_ssh_argv`: -p, -J, -o ForwardAgent, then user@host).
    let store = test_store();
    let group = store
        .create_group(&crate::store::NewHostGroup {
            name: "prod".into(),
            default_username: Some("deploy".into()),
            default_port: Some(2222),
            default_proxy_jump: Some("bastion".into()),
            default_transport: Some(SessionTransport::Ssh),
            default_forward_agent: Some(true),
            ..Default::default()
        })
        .unwrap();
    let mut nh = NewHost::launcher("web", "10.0.0.1");
    nh.group_id = Some(group.id);
    nh.port = None;
    nh.forward_agent = None;
    nh.transport = None;
    let managed = store.create_host(&nh).unwrap();

    let resolved = store.resolve_connection(&managed).unwrap();
    assert_eq!(resolved.port, 2222);
    assert_eq!(resolved.username.as_deref(), Some("deploy"));
    let argv = resolved_session_argv(&managed, &resolved, &default_ssh_config());
    assert_eq!(
        argv,
        vec![
            "ssh",
            "-p",
            "2222",
            "-J",
            "bastion",
            "-o",
            "ForwardAgent=yes",
            "deploy@10.0.0.1",
        ]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>(),
    );
}

#[test]
pub(crate) fn connect_argv_expands_launcher_only_jump_hops() {
    // A hop naming a host that exists only in launcher.db is unknown to ssh
    // (`ssh -J bastion-eu` looks the name up in DNS / ~/.ssh/config and fails),
    // so connect must hand ssh `user@address:port`. The first hop also brings
    // a launcher hop's own jump (jump-2 via bastion-eu) is never followed, since
    // ssh cannot see it; unknown tokens stay as typed.
    let store = test_store();
    let mut eu = NewHost::launcher("bastion-eu", "10.20.0.2");
    eu.username = Some("ops".into());
    store.create_host(&eu).unwrap();
    let mut j2 = NewHost::launcher("jump-2", "10.20.9.2");
    j2.username = Some("ops".into());
    j2.port = Some(2200);
    j2.proxy_jump = Some("bastion-eu".into());
    store.create_host(&j2).unwrap();
    let mut db = NewHost::launcher("db-1", "10.20.4.11");
    db.proxy_jump = Some("jump-2,dns.example.com".into());
    let managed = store.create_host(&db).unwrap();

    let resolved = store.resolve_connection(&managed).unwrap();
    let want = "ops@10.20.9.2:2200,dns.example.com";
    assert_eq!(resolved.jump_argv.as_deref(), Some(want));
    // The stored / displayed / exported value is untouched.
    assert_eq!(
        resolved.proxy_jump.as_deref(),
        Some("jump-2,dns.example.com")
    );
    let argv = resolved_session_argv(&managed, &resolved, &default_ssh_config());
    let at = argv.iter().position(|a| a == "-J").unwrap();
    assert_eq!(argv[at + 1], want);

    // Oracle: real ssh accepts the expanded jump list and reports it back.
    if std::process::Command::new("ssh").arg("-V").output().is_ok() {
        let out = std::process::Command::new("ssh")
            .args(["-F", "/dev/null", "-G"])
            .args(&argv[1..])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.lines().any(|l| l == format!("proxyjump {want}")),
            "ssh -G did not report the jump: {text}"
        );
    }
}

#[test]
pub(crate) fn a_bad_stored_jump_hop_is_a_notice_not_an_error_that_ends_the_tui() {
    // Regression: `resolve_connection` refuses a hop ssh must not be handed
    // (leading `-`); connect and push key propagated that with `?` to the event
    // loop, which ended the TUI. The user must get a notice instead.
    let mut app = crate::app::tests::test_app(vec![]);
    let mut nh = NewHost::launcher("victim", "10.0.0.9");
    nh.proxy_jump = Some("-oProxyCommand=id".into());
    let managed = app.store().create_host(&nh).unwrap();
    app.reload_hosts().unwrap();
    let entry = HostEntry::from_managed(managed);

    assert!(app.connect_host_entry(entry.clone()).is_ok());
    assert!(app.sessions.is_empty(), "nothing may be spawned");
    let notice = app.host_notice.clone().unwrap_or_default();
    assert!(
        notice.contains("victim") && notice.contains("not a valid"),
        "{notice}"
    );

    // Push key: a real (generated) key so the failure is the hop, not the key.
    app.host_notice = None;
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("id");
    assert!(std::process::Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-q", "-f", key.to_str().unwrap()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false));
    let identity = crate::store::Identity {
        id: 1,
        name: "k".into(),
        username: None,
        private_key: Some(key),
        certificate: None,
        has_password: false,
    };
    assert!(app.push_public_key_to_host(&entry, &identity).is_ok());
    assert!(app.sessions.is_empty());
    let notice = app.host_notice.clone().unwrap_or_default();
    assert!(notice.contains("not a valid"), "{notice}");
}

#[test]
pub(crate) fn an_expanded_hop_never_injects_a_second_hop_from_the_database() {
    // A saved hop whose stored address is `evil,other` would, written verbatim
    // into `-J`, add a second jump host. Sending the hop's name instead would let
    // ssh resolve it to some other machine, so such a host is refused.
    let store = test_store();
    for (name, addr, user) in [
        ("comma", "evil,other", None),
        ("space", "a b", None),
        ("at", "10.0.0.1", Some("a@b")),
        ("fine", "10.0.0.7", Some("ops")),
    ] {
        let mut h = NewHost::launcher(name, addr);
        h.username = user.map(String::from);
        store.create_host(&h).unwrap();
    }
    for bad in ["comma", "space"] {
        let mut db = NewHost::launcher(format!("db-{bad}"), "10.0.0.5");
        db.proxy_jump = Some(bad.into());
        let managed = store.create_host(&db).unwrap();
        assert!(store.resolve_connection(&managed).is_err(), "{bad} refused");
    }
    // ssh splits the user on the last `@`: `a@b` as a user is one valid hop.
    let mut db = NewHost::launcher("db-at", "10.0.0.5");
    db.proxy_jump = Some("at".into());
    let managed = store.create_host(&db).unwrap();
    let r = store.resolve_connection(&managed).unwrap();
    assert_eq!(r.jump_argv.as_deref(), Some("a@b@10.0.0.1"));
    let mut db = NewHost::launcher("db-fine", "10.0.0.5");
    db.proxy_jump = Some("fine".into());
    let managed = store.create_host(&db).unwrap();
    let r = store.resolve_connection(&managed).unwrap();
    assert_eq!(r.jump_argv.as_deref(), Some("ops@10.0.0.7"));
}

#[test]
pub(crate) fn fallback_paths_refuse_a_host_with_an_invalid_jump_instead_of_going_direct() {
    // Tunnel, broadcast and SFTP all fall back past `resolve_connection` when
    // it fails. None of them may then connect without the jump.
    let mut app = crate::app::tests::test_app(vec![]);
    let mut nh = NewHost::launcher("victim", "10.0.0.9");
    nh.proxy_jump = Some("-oProxyCommand=id".into());
    let victim = app.store().create_host(&nh).unwrap();
    let tunnel_id = app
        .store()
        .create_tunnel(&crate::store::NewTunnel {
            host_id: Some(victim.id),
            tunnel_type: crate::store::TunnelType::Local,
            local_port: 18080,
            remote_host: "localhost".into(),
            remote_port: 80,
            label: None,
            auto_connect: false,
        })
        .unwrap();
    app.reload_hosts().unwrap();
    app.reload_tunnels().unwrap();

    // Tunnel: refused with the reason, nothing running.
    app.toggle_tunnel_by_id(tunnel_id).unwrap();
    let notice = app.tunnel_notice.clone().unwrap_or_default();
    assert!(notice.contains("not a valid"), "{notice}");
    assert!(!app.tunnel_manager.is_running(tunnel_id));
    assert!(!app.tunnel_manager.has_child(tunnel_id));

    // Broadcast: the host is left out, and the user is told why.
    app.open_broadcast_for_hosts(vec![victim.id], "victim only".into());
    assert!(app.broadcast_setup.is_none(), "no candidates, no wizard");
    let notice = app.host_notice.clone().unwrap_or_default();
    assert!(
        notice.contains("victim") && notice.contains("not a valid"),
        "{notice}"
    );

    // SFTP: the host keeps a jump, so the existing no-SFTP-over-ProxyJump
    // refusal fires instead of a direct session.
    let entry = HostEntry::from_managed(victim);
    let host = crate::app::sftp_ssh_host(app.resolver.as_ref(), app.store(), &entry);
    assert!(host.proxy_jump.is_some());
}

#[test]
pub(crate) fn a_tunnel_whose_inherited_route_is_refused_does_not_start_direct() {
    // The group's default jump names the host itself: the resolver refuses
    // the route. The stored row has no jump of its own, so falling back to it
    // would run the tunnel straight to the host.
    let mut app = crate::app::tests::test_app(vec![]);
    let group = app
        .store()
        .create_group(&crate::store::NewHostGroup {
            name: "team-prod".into(),
            default_proxy_jump: Some("dest-1".into()),
            ..Default::default()
        })
        .unwrap();
    let host = app
        .store()
        .create_host(&NewHost::launcher("dest-1", "192.0.2.31"))
        .unwrap();
    app.store().add_host_to_group(host.id, group.id).unwrap();
    let tunnel_id = app
        .store()
        .create_tunnel(&crate::store::NewTunnel {
            host_id: Some(host.id),
            tunnel_type: crate::store::TunnelType::Local,
            local_port: 18081,
            remote_host: "localhost".into(),
            remote_port: 80,
            label: None,
            auto_connect: false,
        })
        .unwrap();
    app.reload_hosts().unwrap();
    app.reload_tunnels().unwrap();

    app.toggle_tunnel_by_id(tunnel_id).unwrap();
    let notice = app.tunnel_notice.clone().unwrap_or_default();
    assert!(notice.contains("jumps through itself"), "{notice}");
    assert!(!app.tunnel_manager.is_running(tunnel_id));
    assert!(!app.tunnel_manager.has_child(tunnel_id));
}

#[test]
pub(crate) fn a_tunnel_edited_or_deleted_elsewhere_does_not_keep_its_old_child() {
    // Nothing listens on port 1: the child only has to exist until checked.
    let mut app = crate::app::tests::test_app(vec![]);
    let _cfg = offline_ssh_config(&mut app);
    let mut nh = NewHost::launcher("dest-1", "127.0.0.1");
    nh.port = Some(1);
    let host = app.store().create_host(&nh).unwrap();
    let new = |local_port: u16| crate::store::NewTunnel {
        host_id: Some(host.id),
        tunnel_type: crate::store::TunnelType::Local,
        local_port,
        remote_host: "localhost".into(),
        remote_port: 80,
        label: None,
        auto_connect: false,
    };
    let id = app.store().create_tunnel(&new(18086)).unwrap();
    app.reload_hosts().unwrap();
    app.reload_tunnels().unwrap();
    app.toggle_tunnel_by_id(id).unwrap();
    assert!(app.tunnel_manager.has_child(id));

    // Another window moves the forward: ours restarts on the new definition.
    assert!(app.store().update_tunnel(id, &new(18087)).unwrap());
    app.tunnel_notice = None;
    app.sync_tunnels_from_store().unwrap();
    assert!(app.tunnel_manager.has_child(id));
    assert_eq!(app.tunnel_notice.as_deref(), Some("Started tunnel :18087"));

    // Same, with the edit already pulled in by another reload (a tab switch).
    assert!(app.store().update_tunnel(id, &new(18090)).unwrap());
    app.reload_tunnels().unwrap();
    app.tunnel_notice = None;
    app.sync_tunnels_from_store().unwrap();
    assert!(app.tunnel_manager.has_child(id));
    assert_eq!(app.tunnel_notice.as_deref(), Some("Started tunnel :18090"));

    // Nothing changed since: the child is left alone.
    app.tunnel_notice = None;
    app.sync_tunnels_from_store().unwrap();
    assert_eq!(app.tunnel_notice, None);

    // Deleted elsewhere while our edit form is open: saving stops the child.
    app.tunnel_form = Some(crate::app::TunnelFormEdit {
        editing_id: Some(id),
        tunnel_type: crate::store::TunnelType::Local,
        local_port: "18088".into(),
        remote_host: "localhost".into(),
        remote_port: "80".into(),
        host_id: Some(host.id),
        label: String::new(),
        auto_connect: false,
        active_field: crate::app::TunnelFormField::Host,
        editing: false,
        edit_snapshot: String::new(),
        dirty: true,
        cursor: 0,
    });
    assert!(app.store().delete_tunnel(id).unwrap());
    app.save_tunnel_form().unwrap();
    assert!(!app.tunnel_manager.has_child(id));
}

#[test]
pub(crate) fn a_failed_tunnel_edit_keeps_the_old_definition() {
    let mut app = crate::app::tests::test_app(vec![]);
    let host = app
        .store()
        .create_host(&NewHost::launcher("dest-1", "192.0.2.61"))
        .unwrap();
    let id = app
        .store()
        .create_tunnel(&crate::store::NewTunnel {
            host_id: Some(host.id),
            tunnel_type: crate::store::TunnelType::Local,
            local_port: 18082,
            remote_host: "localhost".into(),
            remote_port: 80,
            label: Some("db".into()),
            auto_connect: false,
        })
        .unwrap();
    let edit = |host_id: i64, local_port: &str| crate::app::TunnelFormEdit {
        editing_id: Some(id),
        tunnel_type: crate::store::TunnelType::Local,
        local_port: local_port.into(),
        remote_host: "localhost".into(),
        remote_port: "80".into(),
        host_id: Some(host_id),
        label: "db".into(),
        auto_connect: false,
        active_field: crate::app::TunnelFormField::Host,
        editing: false,
        edit_snapshot: String::new(),
        dirty: true,
        cursor: 0,
    };

    // The picked host no longer exists: the write fails on its foreign key.
    // The form stays open with the reason; the event loop is not unwound.
    app.tunnel_form = Some(edit(host.id + 1000, "18083"));
    app.save_tunnel_form().unwrap();
    let notice = app.tunnel_notice.clone().unwrap_or_default();
    assert!(notice.starts_with("Not saved:"), "{notice}");
    assert_eq!(app.tunnel_form.as_ref().unwrap().local_port, "18083");
    let kept = app
        .store()
        .get_tunnel(id)
        .unwrap()
        .expect("old tunnel kept");
    assert_eq!(kept.local_port, 18082);

    // A good edit changes the same row.
    app.tunnel_form = Some(edit(host.id, "18084"));
    app.save_tunnel_form().unwrap();
    let tunnels = app.store().list_tunnels().unwrap();
    assert_eq!(tunnels.len(), 1);
    assert_eq!((tunnels[0].id, tunnels[0].local_port), (id, 18084));
}

#[test]
pub(crate) fn a_chain_resolves_each_hops_own_stored_secret_and_never_the_targets() {
    use crate::credentials::PasswordStore;
    use crate::session::auth_prompt::PromptClass;
    // you -> hop-1 -> hop-2 -> dest-1, all saved hosts with a stored password.
    let (app, secrets) = crate::app::tests::test_app_with_secrets(vec![]);
    let mk = |name: &str, addr: &str, user: &str, jump: Option<&str>| {
        let mut h = NewHost::launcher(name, addr);
        h.username = Some(user.into());
        h.proxy_jump = jump.map(String::from);
        app.store().create_host(&h).unwrap()
    };
    let lb1 = mk("hop-1", "192.0.2.11", "ops", None);
    let lb2 = mk("hop-2", "192.0.2.12", "ops", None);
    let target = mk("dest-1", "192.0.2.91", "ops", Some("hop-1,hop-2"));
    mk("hop-3", "192.0.2.13", "ops", None);
    for (host, pw) in [
        (&lb1, "hop-1-pw"),
        (&lb2, "hop-2-pw"),
        (&target, "dest-1-pw"),
    ] {
        secrets
            .set(&crate::credentials::host_key(host.id), pw)
            .unwrap();
    }
    let mut app = app;
    app.reload_hosts().unwrap();

    let resolved = app.store().resolve_connection(&target).unwrap();
    let jump = resolved.proxy_jump.as_deref();
    let staged = hop_secrets(app.store(), &app.hosts, secrets.as_ref(), jump, true);
    // References only: no stored secret is read, nor copied anywhere.
    let view: Vec<(&str, &str, &[crate::credentials::SecretRef])> = staged
        .iter()
        .map(|h| {
            (
                h.user.as_deref().unwrap_or(""),
                h.host.as_str(),
                h.refs.as_slice(),
            )
        })
        .collect();
    let key = |id| {
        [crate::credentials::SecretRef::Key(
            crate::credentials::host_key(id),
        )]
    };
    assert_eq!(
        view,
        [
            ("ops", "192.0.2.11", key(lb1.id).as_slice()),
            ("ops", "192.0.2.12", key(lb2.id).as_slice())
        ]
    );
    assert!(!format!("{staged:?}").contains("-pw"));
    // A saved hop with nothing stored (key auth) is not staged at all, so
    // callers keep BatchMode and strict host-key checking for key-only chains.
    let only_lb3 = hop_secrets(
        app.store(),
        &app.hosts,
        secrets.as_ref(),
        Some("hop-3"),
        true,
    );
    assert!(only_lb3.is_empty());
    let mixed = hop_secrets(
        app.store(),
        &app.hosts,
        secrets.as_ref(),
        Some("hop-1,hop-3"),
        true,
    );
    assert_eq!(mixed.len(), 1);
    assert!(staged.iter().all(|h| h.class == PromptClass::Password));

    // Lazy form: nothing is read until a hop asks, and then only that hop's.
    let creds: Vec<_> = hop_specs(app.store(), &app.hosts, jump.unwrap(), true)
        .into_iter()
        .map(|s| {
            s.lazy(std::sync::Arc::new(crate::app::tests::SharedStore(
                secrets.clone(),
            )))
        })
        .collect();
    let lb2_cred = crate::session::hop_auth::find(&creds, "ops@192.0.2.12's password: ").unwrap();
    assert_eq!(lb2_cred.name, "hop-2");
    assert_eq!(lb2_cred.host_id, Some(lb2.id));
    assert_eq!(
        lb2_cred.secret(PromptClass::Password).unwrap().value(),
        "hop-2-pw"
    );
    // The target is no hop: its prompt names nobody in the chain.
    assert!(crate::session::hop_auth::find(&creds, "ops@192.0.2.91's password: ").is_none());

    // A hop written as its address is still that host; a raw hop is nobody.
    let by_address = hop_specs(
        app.store(),
        &app.hosts,
        "ops@192.0.2.11:22,ops@192.0.2.1",
        true,
    );
    assert_eq!(by_address.len(), 1);
}

#[test]
pub(crate) fn a_launcher_hop_is_answered_for_the_ssh_that_runs_for_its_address() {
    let (mut app, secrets) = crate::app::tests::test_app_with_secrets(vec![]);
    let mut h = NewHost::launcher("hop-1", "192.0.2.21");
    h.username = Some("ops".into());
    app.store().create_host(&h).unwrap();
    app.reload_hosts().unwrap();
    // `-J` names the launcher-only hop by its address, so the ssh process
    // that connects to it runs for the address, never for the name.
    assert_eq!(app.store().expand_jump("hop-1").unwrap(), "ops@192.0.2.21");
    let creds = |expanded: bool| -> Vec<_> {
        hop_specs(app.store(), &app.hosts, "hop-1", expanded)
            .into_iter()
            .map(|s| {
                s.lazy(std::sync::Arc::new(crate::app::tests::SharedStore(
                    secrets.clone(),
                )))
            })
            .collect()
    };
    const HOP_PID: u32 = 4_000_021;
    crate::session::hop_auth::pretend_target(HOP_PID, "192.0.2.21");
    let prompt = "ops@192.0.2.21's password: ";
    let expanded = creds(true);
    let found = crate::session::hop_auth::find_for(&expanded, prompt, Some(HOP_PID));
    assert_eq!(found.map(|h| h.name.as_str()), Some("hop-1"));

    // An ssh_config alias destination gets no `-J`: ssh takes `ProxyJump hop-1`
    // from the config and runs that hop's ssh for the name as written.
    const ALIAS_HOP_PID: u32 = 4_000_022;
    crate::session::hop_auth::pretend_target(ALIAS_HOP_PID, "hop-1");
    let from_config = creds(false);
    let found = crate::session::hop_auth::find_for(&from_config, prompt, Some(ALIAS_HOP_PID));
    assert_eq!(found.map(|h| h.name.as_str()), Some("hop-1"));
    // And each binding answers only its own ssh.
    assert!(crate::session::hop_auth::find_for(&expanded, prompt, Some(ALIAS_HOP_PID)).is_none());
}

#[test]
pub(crate) fn a_group_inherited_identity_is_where_a_remembered_passphrase_goes() {
    assert_eq!(
        inherited_identity_passphrase_target(Some("/nonexistent/id_ed25519")),
        (true, true)
    );
    // A keyless identity holds the group's shared login password: a key
    // passphrase saved there would overwrite it.
    assert_eq!(inherited_identity_passphrase_target(None), (true, false));
}

/// Connect a host that inherits an identity (with `key`, or keyless) from its
/// group: (a session was armed, its passphrase target is that identity).
fn inherited_identity_passphrase_target(key: Option<&str>) -> (bool, bool) {
    // Nothing listens on port 1: the session only has to exist.
    let mut app = crate::app::tests::test_app(vec![]);
    let _cfg = offline_ssh_config(&mut app);
    let identity = app
        .store()
        .create_identity(&crate::store::NewIdentity {
            name: "ops-admin".into(),
            username: Some("ops".into()),
            private_key: key.map(Into::into),
            certificate: None,
            sort_order: 0,
            has_password: false,
        })
        .unwrap();
    let group = app
        .store()
        .create_group(&crate::store::NewHostGroup {
            name: "team-prod".into(),
            default_identity_id: Some(identity.id),
            ..Default::default()
        })
        .unwrap();
    let mut h = NewHost::launcher("dest-1", "127.0.0.1");
    h.port = Some(1);
    let host = app.store().create_host(&h).unwrap();
    app.store().add_host_to_group(host.id, group.id).unwrap();
    app.reload_hosts().unwrap();
    let entry = HostEntry::from_managed(app.store().get_host(host.id).unwrap().unwrap());
    app.connect_host_entry(entry).unwrap();
    let auth = app.sessions.last().unwrap().auth.as_ref().unwrap();
    (
        auth.host_id.is_some(),
        auth.identity_id == Some(identity.id),
    )
}

#[test]
pub(crate) fn connecting_through_a_chain_arms_the_session_with_each_hops_own_credential() {
    // Nothing listens on port 1: the session only has to exist and carry its
    // hops. ssh is killed when the app drops.
    let mut app = crate::app::tests::test_app(vec![]);
    let _cfg = offline_ssh_config(&mut app);
    let mut hosts = Vec::new();
    for (name, jump) in [
        ("hop-1", None),
        ("hop-2", None),
        ("dest-1", Some("hop-1,hop-2")),
    ] {
        let mut h = NewHost::launcher(name, "127.0.0.1");
        h.port = Some(1);
        h.username = Some("ops".into());
        h.proxy_jump = jump.map(String::from);
        hosts.push(app.store().create_host(&h).unwrap());
    }
    app.reload_hosts().unwrap();
    let entry = HostEntry::from_managed(hosts[2].clone());
    app.connect_host_entry(entry).unwrap();
    let session = app.sessions.last().expect("a session was spawned");
    let names: Vec<&str> = session
        .auth
        .as_ref()
        .expect("an ssh session has the interactive channel")
        .hops
        .iter()
        .map(|h| h.name.as_str())
        .collect();
    assert_eq!(names, ["hop-1", "hop-2"]);
}
