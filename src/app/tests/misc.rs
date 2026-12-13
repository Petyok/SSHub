use super::*;

#[test]
fn alt_p_creates_second_profile_from_single_profile() {
    let dir = tempfile::tempdir().unwrap();
    let roots = crate::profile::RootDirs {
        data_root: dir.path().join("data"),
        config_root: dir.path().join("config"),
        compat: false,
    };
    let mut state = crate::profile::ProfileState::default();
    let active = crate::profile::create_profile(&roots, &mut state, "default").unwrap();
    let mut app = test_app(vec![]);
    app.profile = Some(crate::profile::profile_paths(
        &roots,
        &active,
        dir.path().join("ssh_config"),
    ));
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT))
        .unwrap();
    for c in "work".chars() {
        app.handle_key(key_char(c)).unwrap();
    }
    app.handle_key(key(KeyCode::Enter)).unwrap();
    let saved = crate::profile::ProfileState::load(&roots.data_root)
        .unwrap()
        .unwrap();
    assert!(
        saved.by_name("work").is_some(),
        "Alt+P must open Create directly"
    );
    assert_eq!(saved.profiles.len(), 2);
    assert_eq!(app.profile.as_ref().unwrap().id, active.id);
}

#[test]
pub(crate) fn keyevent_to_spec_roundtrips() {
    let f2 = KeyEvent::new(KeyCode::F(2), KeyModifiers::empty());
    assert_eq!(keyevent_to_spec(&f2).as_deref(), Some("F2"));
    let ctrl_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_eq!(keyevent_to_spec(&ctrl_s).as_deref(), Some("Ctrl+S"));
    // Round-trips through parse_keyspec back to a matching event.
    let spec = keyevent_to_spec(&ctrl_s).unwrap();
    let (code, mods) = parse_keyspec(&spec).unwrap();
    assert!(keyspec_matches(code, mods, &ctrl_s));

    // Regression: a plain (unshifted) letter must serialize lowercase and
    // round-trip so an editor-captured single-letter binding actually fires.
    // A bare uppercase spec means shift+letter, so "g" (not "G") is required.
    let plain_g = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::empty());
    assert_eq!(keyevent_to_spec(&plain_g).as_deref(), Some("g"));
    let (code, mods) = parse_keyspec("g").unwrap();
    assert!(keyspec_matches(code, mods, &plain_g));
    // And a bare uppercase spec must require shift, matching only shift+letter.
    let (code, mods) = parse_keyspec("G").unwrap();
    let shift_g = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::SHIFT);
    assert!(keyspec_matches(code, mods, &shift_g));
    assert!(!keyspec_matches(code, mods, &plain_g));
}

#[test]
pub(crate) fn pasted_key_material_is_written_to_a_file_on_save() {
    let dir = tempfile::tempdir().unwrap();
    crate::config::with_test_home(dir.path(), || {
        let mut app = test_app(vec![("web", host("web"))]);
        app.active_tab = 3;
        app.enter_identity_form(None).unwrap();

        // Name the identity, then paste key material into the key field.
        for c in "pasted-id".chars() {
            app.handle_key(key_char(c)).unwrap();
        }
        while app.identity_form.as_ref().unwrap().field != IdentityFormField::PrivateKey {
            app.handle_key(key(KeyCode::Down)).unwrap();
        }
        let blob = "-----BEGIN OPENSSH PRIVATE KEY-----\nabc123\n-----END OPENSSH PRIVATE KEY-----";
        app.handle_paste(blob).unwrap();
        assert!(app.identity_form.as_ref().unwrap().pasted_key.is_some());

        app.handle_key(key(KeyCode::F(2))).unwrap(); // save
        assert_eq!(app.mode, AppMode::Normal);

        let created = app
            .store
            .get_identity_by_name("pasted-id")
            .unwrap()
            .expect("identity created");
        let path = created.private_key.expect("key path set");
        assert!(path.to_string_lossy().contains("sshub_pasted-id"));
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("BEGIN OPENSSH PRIVATE KEY"));
        assert!(contents.ends_with('\n'));
    });
}

#[test]
pub(crate) fn backspace_discards_pasted_key_blob() {
    let mut app = test_app(vec![("web", host("web"))]);
    app.active_tab = 3;
    app.enter_identity_form(None).unwrap();
    while app.identity_form.as_ref().unwrap().field != IdentityFormField::PrivateKey {
        app.handle_key(key(KeyCode::Down)).unwrap();
    }
    app.handle_paste("-----BEGIN OPENSSH PRIVATE KEY-----\nx\n-----END OPENSSH PRIVATE KEY-----")
        .unwrap();
    assert!(app.identity_form.as_ref().unwrap().pasted_key.is_some());

    app.handle_key(key(KeyCode::Backspace)).unwrap();
    let form = app.identity_form.as_ref().unwrap();
    assert!(form.pasted_key.is_none());
    assert!(form.private_key.is_empty());
}

#[test]
pub(crate) fn paste_in_normal_mode_is_ignored() {
    let mut app = test_app(vec![("web", host("web"))]);
    // A stray paste in Normal must not run commands or change mode.
    app.handle_paste("adq#/").unwrap();
    assert_eq!(app.mode, AppMode::Normal);
    assert!(app.host_form.is_none());
}

#[test]
pub(crate) fn base64_encode_known_vectors() {
    use crate::osc52::base64_encode;
    // Test the standard test vectors plus a few padding cases.
    assert_eq!(base64_encode(b""), "");
    assert_eq!(base64_encode(b"f"), "Zg==");
    assert_eq!(base64_encode(b"fo"), "Zm8=");
    assert_eq!(base64_encode(b"foo"), "Zm9v");
    assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
    assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
    assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    assert_eq!(
        base64_encode(b"Many hands make light work."),
        "TWFueSBoYW5kcyBtYWtlIGxpZ2h0IHdvcmsu"
    );
}

fn ctrl_p() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)
}

#[test]
pub(crate) fn ctrl_p_opens_palette_mode() {
    let mut app = test_app(vec![
        ("web-prod", host("web-prod")),
        ("db-staging", host("db-staging")),
    ]);
    legacy_meta(&mut app.hosts[0]).tags = vec!["prod".into()];
    legacy_meta(&mut app.hosts[1]).tags = vec!["staging".into()];
    app.rebuild_filter();

    app.handle_key(ctrl_p()).unwrap();
    assert_eq!(app.mode, AppMode::Palette);
    assert_eq!(app.palette_results.len(), 2);

    app.handle_key(key_char('w')).unwrap();
    assert_eq!(app.palette_query, "w");
    assert_eq!(app.palette_results.len(), 1);
}

#[test]
pub(crate) fn bare_char_does_not_open_palette() {
    // Type-ahead was removed: a bare letter in Normal mode must not open the
    // palette (it stays a normal-mode shortcut / no-op).
    let mut app = test_app(vec![
        ("web-prod", host("web-prod")),
        ("db-staging", host("db-staging")),
    ]);
    app.rebuild_filter();

    app.handle_key(key_char('w')).unwrap();
    assert_ne!(app.mode, AppMode::Palette);
    assert!(app.palette_query.is_empty());
}

#[test]
pub(crate) fn palette_types_nav_letters() {
    // Regression: j/k are bound to move down/up, but inside the palette they
    // must be query text, not navigation — otherwise "jira" becomes "ira".
    let mut app = test_app(vec![("jira", host("jira")), ("kafka", host("kafka"))]);
    app.rebuild_filter();

    app.handle_key(ctrl_p()).unwrap();
    assert_eq!(app.mode, AppMode::Palette);
    for c in "jira".chars() {
        app.handle_key(key_char(c)).unwrap();
    }
    assert_eq!(app.mode, AppMode::Palette);
    assert_eq!(app.palette_query, "jira");
    assert_eq!(app.palette_results.len(), 1);
}

#[test]
pub(crate) fn clear_ssh_log_keeps_command_line() {
    use crate::ssh::probe::{LogLevel, SshLogEntry};
    let mut app = test_app(vec![("web", host("web"))]);

    let mk = |line: &str| SshLogEntry {
        host_name: "web".into(),
        line: line.into(),
        level: LogLevel::Info,
        timestamp: 0,
    };
    app.push_ssh_log(mk("$ ssh web"));
    app.push_ssh_log(mk("debug1: handshake noise"));
    app.push_ssh_log(mk("debug1: more noise"));

    // On connect the handshake noise is dropped, but the command line survives
    // so the dashboard still shows how the host was connected to.
    app.clear_ssh_log_for_host("web");
    assert_eq!(app.ssh_log.len(), 1);
    assert_eq!(app.ssh_log[0].line, "$ ssh web");
}

#[test]
pub(crate) fn navigation_wraps_around() {
    let mut app = test_app(vec![("a", host("a")), ("b", host("b"))]);
    assert_eq!(app.selected, 0);

    // Up from first wraps to last
    app.handle_key(key(KeyCode::Up)).unwrap();
    assert_eq!(app.selected, 1);

    // Down from last wraps to first
    app.handle_key(key(KeyCode::Down)).unwrap();
    assert_eq!(app.selected, 0);

    // Normal forward navigation
    app.handle_key(key(KeyCode::Down)).unwrap();
    assert_eq!(app.selected, 1);
}

#[test]
pub(crate) fn j_k_type_into_search_query() {
    // In Search mode j/k are query text (not navigation) so host names like
    // "jira"/"kafka" are typeable; list movement is on the arrow keys.
    let mut app = test_app(vec![("a", host("a")), ("b", host("b"))]);
    app.mode = AppMode::Search;

    app.handle_key(key_char('j')).unwrap();
    app.handle_key(key_char('k')).unwrap();
    assert_eq!(app.search_query, "jk");
    assert_eq!(app.selected, 0);

    // Arrows still navigate the filtered list.
    app.search_query.clear();
    app.rebuild_filter();
    app.handle_key(key(KeyCode::Down)).unwrap();
    assert_eq!(app.selected, 1);
}

/// `/` is a list filter, not a quick-connect: Enter applies it and hands the
/// filtered list back to normal navigation, so the edit key works on a match.
#[test]
pub(crate) fn slash_enter_applies_filter_and_edit_opens_the_match() {
    let mut app = test_app(vec![]);
    for (name, addr) in [("db-01", "10.0.0.1"), ("web-01", "10.0.0.2")] {
        app.store
            .create_host(&crate::store::NewHost::launcher(name, addr))
            .unwrap();
    }
    app.reload_hosts().unwrap();

    app.handle_key(key_char('/')).unwrap();
    assert_eq!(app.mode, AppMode::Search);
    for c in "web".chars() {
        app.handle_key(key_char(c)).unwrap();
    }
    app.handle_key(key(KeyCode::Enter)).unwrap();

    assert_eq!(app.mode, AppMode::Normal);
    assert_eq!(app.search_query, "web", "Enter keeps the filter applied");
    assert_eq!(app.filtered_indices.len(), 1);
    assert_eq!(app.selected_entry().unwrap().name(), "web-01");

    app.handle_key(key_char('e')).unwrap();
    assert_eq!(app.mode, AppMode::HostForm);
    assert_eq!(app.host_form.as_ref().unwrap().address, "10.0.0.2");
}

#[test]
pub(crate) fn esc_clears_an_applied_search_and_slash_refines_it() {
    let mut app = test_app(vec![("web", host("web")), ("db", host("db"))]);
    app.handle_key(key_char('/')).unwrap();
    app.handle_key(key_char('w')).unwrap();
    app.handle_key(key(KeyCode::Enter)).unwrap();
    assert_eq!(app.filtered_indices.len(), 1);

    // A second `/` reopens the input with the query kept.
    app.handle_key(key_char('/')).unwrap();
    assert_eq!(app.mode, AppMode::Search);
    assert_eq!(app.search_query, "w");
    app.handle_key(key(KeyCode::Enter)).unwrap();

    app.handle_key(key(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, AppMode::Normal);
    assert!(app.search_query.is_empty());
    assert_eq!(app.filtered_indices.len(), 2);
}

#[test]
pub(crate) fn sort_mode_label_orders_by_display_name() {
    let store = test_store();
    let default_id = store.get_identity_by_name("Default").unwrap().unwrap().id;
    store
        .create_host(&NewHost {
            name: "z-host".into(),
            label: Some("Zulu".into()),
            address: "10.0.0.1".into(),
            port: Some(22),
            group_id: None,
            identity_id: Some(default_id),
            tags: vec![],
            notes: None,
            ..Default::default()
        })
        .unwrap();
    store
        .create_host(&NewHost {
            name: "a-host".into(),
            label: Some("Alpha".into()),
            address: "10.0.0.2".into(),
            port: Some(22),
            group_id: None,
            identity_id: Some(default_id),
            tags: vec![],
            notes: None,
            ..Default::default()
        })
        .unwrap();

    let mut app = App::new_with_deps(
        AppConfig::default(),
        AppDeps {
            resolver: Box::new(MockResolver::new(vec![])),
            metadata: Arc::new(MetadataDb::default()),
            store,
            password_store: Box::new(crate::credentials::NoopPasswordStore),
        },
    );
    app.reload_hosts().unwrap();
    assert_eq!(
        app.filtered_indices
            .iter()
            .map(|&i| app.hosts[i].name().to_string())
            .collect::<Vec<_>>(),
        vec!["a-host", "z-host"]
    );
}

#[test]
pub(crate) fn reload_hosts_skips_unresolved_and_preserves_selection() {
    struct PartialResolver {
        order: Vec<String>,
    }

    impl HostResolver for PartialResolver {
        fn list_hosts(&self) -> Result<Vec<String>> {
            Ok(self.order.clone())
        }

        fn resolve_host(&self, name: &str) -> Result<SshHost> {
            if name == "bad" {
                anyhow::bail!("simulated resolve failure");
            }
            Ok(host(name))
        }
    }

    let metadata: Arc<dyn MetadataStore> = Arc::new(MetadataDb::default());
    let mut app = App::new_with_deps(
        AppConfig::default(),
        AppDeps {
            resolver: Box::new(PartialResolver {
                order: vec!["good".into(), "bad".into(), "also".into()],
            }),
            metadata,
            store: test_store(),
            password_store: Box::new(crate::credentials::NoopPasswordStore),
        },
    );
    app.reload_hosts().unwrap();
    assert_eq!(app.hosts.len(), 2);
    assert!(app.hosts.iter().all(|e| e.name() != "bad"));

    app.handle_key(key(KeyCode::Down)).unwrap();
    assert_eq!(app.selected_entry().unwrap().name(), "good");

    app.reload_hosts().unwrap();
    assert_eq!(app.selected_entry().unwrap().name(), "good");
}

fn key_shift(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::SHIFT)
}

#[test]
pub(crate) fn nested_groups_build_tree_and_collapse_subtree() {
    use crate::store::{NewHost, NewHostGroup};

    let store = test_store();
    let parent = store
        .create_group(&NewHostGroup {
            name: "prod".into(),
            sort_order: 0,
            ..Default::default()
        })
        .unwrap();
    let child = store
        .create_group(&NewHostGroup {
            name: "eu".into(),
            sort_order: 1,
            parent_id: Some(parent.id),
            ..Default::default()
        })
        .unwrap();
    store
        .create_host(&NewHost {
            name: "p1".into(),
            address: "10.0.0.1".into(),
            port: Some(22),
            group_id: Some(parent.id),
            ..Default::default()
        })
        .unwrap();
    store
        .create_host(&NewHost {
            name: "e1".into(),
            address: "10.0.0.2".into(),
            port: Some(22),
            group_id: Some(child.id),
            ..Default::default()
        })
        .unwrap();

    let mut app = App::new_with_deps(
        AppConfig::default(),
        AppDeps {
            resolver: Box::new(MockResolver::new(vec![])),
            metadata: Arc::new(MetadataDb::default()),
            store,
            password_store: Box::new(crate::credentials::NoopPasswordStore),
        },
    );
    app.reload_hosts().unwrap();

    // DFS order: parent header, its host, child header (depth 1), its host.
    assert_eq!(app.group_sections[0].depth, 0);
    assert_eq!(app.group_sections[1].depth, 1);
    assert_eq!(app.nav_rows.len(), 4);
    assert!(matches!(app.nav_rows[0], NavRow::Header(0)));
    assert!(matches!(app.nav_rows[2], NavRow::Header(1)));

    // Collapsing the parent hides the child header AND its host.
    app.toggle_group_by_section(0);
    assert_eq!(
        app.nav_rows.len(),
        1,
        "only the parent header stays visible"
    );
    assert!(matches!(app.nav_rows[0], NavRow::Header(0)));

    // A group can't parent itself or a descendant (would cycle).
    let eligible = app.eligible_parents(Some(parent.id));
    assert!(!eligible.contains(&parent.id));
    assert!(!eligible.contains(&child.id));
    // The child, however, may still be reparented under unrelated groups.
    assert!(app.eligible_parents(Some(child.id)).contains(&parent.id));
}

#[test]
pub(crate) fn shift_arrow_jumps_between_group_headers() {
    use crate::store::{NewHost, NewHostGroup};

    let store = test_store();
    let g1 = store
        .create_group(&NewHostGroup {
            name: "alpha".into(),
            sort_order: 0,
            ..Default::default()
        })
        .unwrap();
    let g2 = store
        .create_group(&NewHostGroup {
            name: "beta".into(),
            sort_order: 1,
            ..Default::default()
        })
        .unwrap();
    store
        .create_host(&NewHost {
            name: "a1".into(),
            address: "10.0.0.1".into(),
            port: Some(22),
            group_id: Some(g1.id),
            ..Default::default()
        })
        .unwrap();
    store
        .create_host(&NewHost {
            name: "b1".into(),
            address: "10.0.0.2".into(),
            port: Some(22),
            group_id: Some(g2.id),
            ..Default::default()
        })
        .unwrap();

    let mut app = App::new_with_deps(
        AppConfig::default(),
        AppDeps {
            resolver: Box::new(MockResolver::new(vec![])),
            metadata: Arc::new(MetadataDb::default()),
            store,
            password_store: Box::new(crate::credentials::NoopPasswordStore),
        },
    );
    app.reload_hosts().unwrap();

    // Tree: [Header alpha, Host a1, Header beta, Host b1]
    assert_eq!(app.nav_rows.len(), 4);
    assert!(matches!(app.nav_rows[0], NavRow::Header(0)));
    assert!(matches!(app.nav_rows[2], NavRow::Header(1)));

    // On first host inside alpha — Shift+Down lands on beta header.
    app.selected = 1;
    app.handle_key(key_shift(KeyCode::Down)).unwrap();
    assert_eq!(app.selected, 2);
    assert_eq!(app.selected_nav_header(), Some(1));

    // Shift+Down wraps to alpha header.
    app.handle_key(key_shift(KeyCode::Down)).unwrap();
    assert_eq!(app.selected, 0);
    assert_eq!(app.selected_nav_header(), Some(0));

    // Shift+Up from alpha header wraps to beta.
    app.handle_key(key_shift(KeyCode::Up)).unwrap();
    assert_eq!(app.selected, 2);
}

#[test]
pub(crate) fn help_scroll_stops_at_render_ceiling() {
    // Regression: Down used to clamp at line_count-1 while the renderer
    // clamps at line_count - body_height. The gap banked invisible presses
    // that Up had to unwind before the view moved.
    let mut app = test_app(vec![("web", host("web"))]);
    app.terminal_area = ratatui::layout::Rect::new(0, 0, 80, 24);
    app.handle_key(key_char('?')).unwrap();
    assert_eq!(app.mode, AppMode::Help);

    let max = crate::tui::help_max_scroll(
        app.terminal_area,
        &app.help_query,
        app.config.keybinds.primary(KeyAction::ProfilesManage),
    );
    assert!(max > 0, "help content must overflow a 24-row terminal");
    for _ in 0..500 {
        app.handle_key(key(KeyCode::Down)).unwrap();
    }
    assert_eq!(app.help_scroll, max);
    // The very next Up must move the view immediately.
    app.handle_key(key(KeyCode::Up)).unwrap();
    assert_eq!(app.help_scroll, max - 1);
    // End lands on the same ceiling.
    app.handle_key(key(KeyCode::End)).unwrap();
    assert_eq!(app.help_scroll, max);
}

/// The smoothed host-list scroll (#35) must start settled, chase a moved
/// target across several frames rather than snapping, and eventually land on
/// it exactly.
#[test]
fn host_scroll_chases_its_target_over_several_frames() {
    let hosts: Vec<(String, SshHost)> = (0..40)
        .map(|i| (format!("h{i:02}"), host(&format!("h{i:02}"))))
        .collect();
    let mut app = test_app(hosts.iter().map(|(n, h)| (n.as_str(), h.clone())).collect());
    let body_h = 10;

    // First draw adopts the target outright: the list must not scroll in from
    // row zero when the app opens on a selection halfway down.
    app.selected = 20;
    let first = app.host_scroll_advance(body_h);
    assert_eq!(first, app.host_scroll_offset(body_h));
    assert!(!app.host_scroll_moving.get());

    // Jump the selection to the end: the next frame moves toward the new
    // target without reaching it, and reports itself as moving. Frames are
    // backdated by a 60fps tick, since the chase is driven by wall-clock time
    // and a test runs its frames back to back.
    let tick = |app: &App| {
        app.host_scroll_at.set(Some(
            std::time::Instant::now() - std::time::Duration::from_millis(16),
        ));
    };
    app.selected = app.nav_rows.len() - 1;
    let target = app.host_scroll_offset(body_h);
    tick(&app);
    let stepped = app.host_scroll_advance(body_h);
    assert!(app.host_scroll_moving.get(), "should report as moving");
    assert!(
        stepped > first && stepped < target,
        "expected a step between {first} and {target}, got {stepped}"
    );
    // Hit-testing agrees with what was drawn, mid-scroll.
    assert_eq!(app.host_scroll_shown(body_h), stepped);

    // Given enough frames it settles exactly on the target and stops asking
    // for more of them.
    for _ in 0..200 {
        tick(&app);
        app.host_scroll_advance(body_h);
    }
    assert_eq!(app.host_scroll_advance(body_h), target);
    assert!(!app.host_scroll_moving.get());
}

/// Reduced motion keeps the list pinned to the target offset, with no chase.
#[test]
fn host_scroll_snaps_under_reduced_motion() {
    let hosts: Vec<(String, SshHost)> = (0..40)
        .map(|i| (format!("h{i:02}"), host(&format!("h{i:02}"))))
        .collect();
    let mut app = test_app(hosts.iter().map(|(n, h)| (n.as_str(), h.clone())).collect());
    app.config.appearance.disable_animation = true;
    let body_h = 10;

    app.selected = 0;
    app.host_scroll_advance(body_h);
    app.selected = app.nav_rows.len() - 1;
    let target = app.host_scroll_offset(body_h);
    assert_eq!(app.host_scroll_advance(body_h), target);
    assert!(!app.host_scroll_moving.get());
}

/// A zoom morph's rects are absolute cells fixed at key-press, so a resize
/// must drop it instead of drawing the slide at stale coordinates.
#[test]
fn terminal_resize_drops_the_zoom_animation() {
    let mut app = test_app(vec![("web", host("web"))]);
    app.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
    app.detect_tab_switch();
    let r = ratatui::layout::Rect::new(0, 0, 4, 2);
    app.zoom_anim = Some(crate::tui::tween::SlideAnim::new(
        r,
        r,
        std::time::Duration::from_millis(300),
    ));
    app.detect_tab_switch();
    assert!(app.zoom_anim.is_some(), "same size must keep the morph");
    app.terminal_area = ratatui::layout::Rect::new(0, 0, 80, 24);
    app.detect_tab_switch();
    assert!(app.zoom_anim.is_none(), "a resize must drop the morph");
}

/// Folding a group (#35) keeps `nav_rows` authoritative -- the collapse
/// applies at once -- while the visual rows replay a shrinking prefix of the
/// subtree, so the list closes up a row at a time instead of jumping.
#[test]
fn fold_replays_the_subtree_while_nav_rows_collapse_at_once() {
    let store = test_store();
    let group = store
        .create_group(&NewHostGroup {
            name: "prod".into(),
            ..Default::default()
        })
        .unwrap();
    for i in 0..4 {
        store
            .create_host(&NewHost {
                name: format!("p{i}"),
                address: format!("10.0.0.{i}"),
                port: Some(22),
                group_id: Some(group.id),
                ..Default::default()
            })
            .unwrap();
    }
    let mut app = App::new_with_deps(
        AppConfig::default(),
        AppDeps {
            resolver: Box::new(MockResolver::new(vec![])),
            metadata: Arc::new(MetadataDb::default()),
            store,
            password_store: Box::new(crate::credentials::NoopPasswordStore),
        },
    );
    app.reload_hosts().unwrap();
    let hosts_shown = |app: &App| {
        app.host_visual_rows()
            .iter()
            .filter(|r| matches!(r, VisualRow::Host { .. }))
            .count()
    };
    assert_eq!(hosts_shown(&app), 4);

    // Folding collapses the tree immediately...
    app.toggle_group_by_section(0);
    assert_eq!(app.nav_rows.len(), 1, "only the header is navigable");
    // ...but the rows are still on screen, replayed from the captured subtree.
    assert_eq!(
        hosts_shown(&app),
        4,
        "full subtree at the start of the fold"
    );

    // Halfway through the (symmetric) reveal, half of them are left.
    app.fold_anim.as_mut().unwrap().at = std::time::Instant::now() - crate::tui::FOLD_ANIM / 2;
    let midway = hosts_shown(&app);
    assert!(
        (1..4).contains(&midway),
        "expected a partial subtree, got {midway}"
    );

    // Once it has run its course nothing is replayed any more.
    app.fold_anim.as_mut().unwrap().at = std::time::Instant::now() - crate::tui::FOLD_ANIM;
    assert_eq!(hosts_shown(&app), 0);

    // Unfolding is the mirror: the rows are live again and revealed over time.
    app.detect_tab_switch();
    app.toggle_group_by_section(0);
    assert_eq!(app.nav_rows.len(), 5, "the subtree is navigable again");
    assert_eq!(hosts_shown(&app), 0, "nothing revealed yet");
    app.fold_anim.as_mut().unwrap().at = std::time::Instant::now() - crate::tui::FOLD_ANIM;
    assert_eq!(hosts_shown(&app), 4);
}

/// A host whose ping class changes flashes on the way to its new colour (#35),
/// while one seen for the first time is already settled.
#[test]
fn ping_class_change_flashes_the_status_dot() {
    let mut app = test_app(vec![("a", host("a"))]);
    let settled = crate::tui::theme::legacy::GREEN;

    // Nothing known about the host yet: no flash to play.
    assert_eq!(app.ping_flash_color("a", settled), settled);

    // First samples arrive: the app opening is not a status change.
    app.ping_data.insert("a".into(), vec![12]);
    app.detect_ping_changes();
    assert_eq!(app.ping_flash_color("a", settled), settled);

    // The host goes unreachable: the dot flashes away from its class colour.
    app.ping_data
        .insert("a".into(), vec![crate::ping::PING_UNREACHABLE]);
    app.detect_ping_changes();
    let flashing = app.ping_flash_color("a", crate::tui::theme::legacy::RED);
    assert_ne!(
        flashing,
        crate::tui::theme::legacy::RED,
        "expected the dot mid-flash, not its resting colour"
    );

    // More samples of the same class don't restart it.
    let at = app.ping_flash.get("a").unwrap().1;
    app.ping_data
        .insert("a".into(), vec![crate::ping::PING_UNREACHABLE; 2]);
    app.detect_ping_changes();
    assert_eq!(
        app.ping_flash.get("a").unwrap().1,
        at,
        "flash not restarted"
    );

    // Once it has run its course the dot is back to its class colour.
    app.ping_flash.insert(
        "a".into(),
        (
            crate::ping::PingClass::Unreachable,
            std::time::Instant::now() - crate::tui::PING_FLASH,
        ),
    );
    assert_eq!(
        app.ping_flash_color("a", crate::tui::theme::legacy::RED),
        crate::tui::theme::legacy::RED
    );
}

/// Switching `Ping hosts` off in Settings (#137) persists, stops the worker
/// (its next send fails, which is what ends the thread) and drops every
/// sample, so a host reads as unknown instead of keeping its last class.
#[test]
fn ping_off_in_settings_stops_the_worker_and_leaves_hosts_unknown() {
    let dir = tempfile::tempdir().unwrap();
    crate::config::with_test_config_dir(dir.path(), || {
        let mut app = test_app(vec![("a", host("a"))]);
        let (tx, rx) = std::sync::mpsc::channel();
        app.ping_rx = Some(rx);
        app.ping_data
            .insert("a".into(), vec![crate::ping::PING_UNREACHABLE]);

        app.mode = AppMode::Settings;
        app.settings_selected = SETTINGS_ITEMS
            .iter()
            .position(|d| d.item == SettingToggle::Ping.into())
            .unwrap();
        app.handle_key(key_char(' ')).unwrap();

        assert!(!crate::config::load_config().unwrap().ping.enabled);
        let probe = crate::ping::PingResult {
            host_name: "a".into(),
            address: "a".into(),
            latency_ms: None,
        };
        assert!(tx.send(probe).is_err(), "worker still has a receiver");
        assert_eq!(
            crate::ping::classify_ping(app.ping_data.get("a").map(Vec::as_slice)),
            crate::ping::PingClass::Unknown
        );
    });
}

/// A host's ping override beats `[ping] enabled` in both directions (#137),
/// and a host taken out of the probe set drops its samples, so it reads as
/// unknown instead of its last class.
#[test]
fn per_host_ping_override_beats_the_global_switch() {
    use crate::session_log::SessionLoggingOverride as O;
    let mut app = test_app(vec![("a", host("a")), ("b", host("b"))]);
    let a = app.hosts.iter().position(|h| h.name() == "a").unwrap();
    let targets = |app: &App| {
        let mut names: Vec<String> = app.ping_targets().into_iter().map(|(n, _)| n).collect();
        names.sort();
        names
    };

    legacy_meta(&mut app.hosts[a]).ping = O::Off;
    assert_eq!(targets(&app), ["b"], "off beats a global on");

    app.config.ping.enabled = false;
    legacy_meta(&mut app.hosts[a]).ping = O::On;
    assert_eq!(targets(&app), ["a"], "on beats a global off");

    app.ping_data.insert("a".into(), vec![12]);
    app.ping_data.insert("b".into(), vec![12]);
    app.start_ping_worker();
    assert!(app.ping_data.contains_key("a"));
    assert!(!app.ping_data.contains_key("b"), "b must read as unknown");
}

/// The flash peaks on the active `text.bright` **role**, not on the semantic
/// token it falls back to.
///
/// The two are identical under `default`, so only a theme that overrides
/// `components.text.bright` away from `semantic.text_bright` can tell a role
/// lookup from a token lookup.
#[test]
fn ping_flash_peaks_on_the_text_bright_role_not_the_semantic_token() {
    use crate::theme::catalog::StyleRole;
    use std::rc::Rc;

    let theme = crate::test_support::resolved_source(
        "markers",
        "schema_version = 1\nname = \"Markers\"\nextends = \"default\"\n\n\
         [components.text]\nbright = { foreground = \"#ff00ff\" }\n",
    );
    assert_ne!(
        theme.style(StyleRole::TextBright).fg,
        Some(theme.semantic().text_bright),
        "the override must differ from the token, or this test proves nothing"
    );

    let mut app = test_app(vec![("a", host("a"))]);
    app.activate_resolved_theme(Rc::new(theme));

    // Freeze the flash at its very start, where the lerp is all peak colour.
    app.ping_flash.insert(
        "a".into(),
        (crate::ping::PingClass::Online, std::time::Instant::now()),
    );
    let settled = crate::tui::theme::legacy::GREEN;
    let flashing = app.ping_flash_color("a", settled);

    // At p ~ 0 the lerp sits on the peak, so the flash must carry the role's
    // magenta and nothing of the semantic token.
    let ratatui::style::Color::Rgb(r, g, b) = flashing else {
        panic!("expected an RGB flash colour, got {flashing:?}");
    };
    assert!(
        r > 0xf0 && g < 0x40 && b > 0xf0,
        "the flash should peak on the `text.bright` role (#ff00ff), got #{r:02x}{g:02x}{b:02x}"
    );
}

/// Reduced motion never flashes.
#[test]
fn ping_flash_is_off_under_reduced_motion() {
    let mut app = test_app(vec![("a", host("a"))]);
    app.config.appearance.disable_animation = true;
    app.ping_data.insert("a".into(), vec![12]);
    app.detect_ping_changes();
    app.ping_flash.insert(
        "a".into(),
        (crate::ping::PingClass::Online, std::time::Instant::now()),
    );
    assert_eq!(
        app.ping_flash_color("a", crate::tui::theme::legacy::GREEN),
        crate::tui::theme::legacy::GREEN
    );
}

/// The header tally counts toward its real values instead of snapping (#35),
/// and lands on them exactly.
#[test]
fn header_stats_count_toward_their_target() {
    let app = test_app(vec![("a", host("a"))]);
    let tick = |app: &App| {
        app.header_stats_at.set(Some(
            std::time::Instant::now() - std::time::Duration::from_millis(16),
        ));
    };

    // First frame adopts the tally outright: no counting up from zero on open.
    assert_eq!(app.header_stats_advance([12, 8, 3, 1]), [12, 8, 3, 1]);
    assert!(!app.header_stats_moving.get());

    // A jump is approached, not taken in one step.
    tick(&app);
    let stepped = app.header_stats_advance([12, 0, 3, 9]);
    assert!(app.header_stats_moving.get());
    assert_eq!(stepped[0], 12, "an unchanged counter stays put");
    assert!(
        (1..8).contains(&stepped[1]) && (1..9).contains(&stepped[3]),
        "expected both counters mid-flight, got {stepped:?}"
    );

    for _ in 0..200 {
        tick(&app);
        app.header_stats_advance([12, 0, 3, 9]);
    }
    assert_eq!(app.header_stats_advance([12, 0, 3, 9]), [12, 0, 3, 9]);
    assert!(!app.header_stats_moving.get());
}

/// A fresh ping reading grows into the sparkline (#35): the newest column
/// starts flat and reaches full height, and a first reading is already there.
#[test]
fn fresh_ping_sample_grows_into_the_sparkline() {
    let mut app = test_app(vec![("a", host("a"))]);
    assert_eq!(app.ping_grow("a"), 1.0, "no data: nothing to grow");

    // First reading: the graph appearing is not a new sample landing.
    app.ping_data.insert("a".into(), vec![12]);
    app.detect_ping_changes();
    assert_eq!(app.ping_grow("a"), 1.0);

    // A new reading starts the column at the floor.
    app.ping_data.insert("a".into(), vec![12, 40]);
    app.detect_ping_changes();
    assert!(app.ping_grow("a") < 1.0, "expected the column mid-growth");

    // A repeated value is not a new reading.
    let at = app.ping_sample.get("a").unwrap().1;
    app.ping_data.insert("a".into(), vec![12, 40, 40]);
    app.detect_ping_changes();
    assert_eq!(app.ping_sample.get("a").unwrap().1, at);

    // Grown out, it draws at full height again.
    app.ping_sample.insert(
        "a".into(),
        (40, std::time::Instant::now() - crate::tui::PING_FLASH),
    );
    assert_eq!(app.ping_grow("a"), 1.0);
}

/// Regression: Shift+P on the hosts tab used to do nothing until the Keys tab
/// had been visited once, because `App::identities` is lazily loaded.
#[test]
fn push_key_from_hosts_opens_picker_without_visiting_keys_tab() {
    let mut app = test_app(vec![("web", host("web"))]);
    app.store
        .create_identity(&crate::store::NewIdentity {
            name: "with-key".into(),
            username: None,
            private_key: Some(std::path::PathBuf::from("~/.ssh/id_ed25519")),
            certificate: None,
            sort_order: 1,
            has_password: false,
        })
        .unwrap();
    assert!(app.identities.is_empty(), "cache starts cold");

    app.trigger_push_key_from_hosts().unwrap();

    assert_eq!(
        app.mode,
        AppMode::PushKeyIdentityPicker,
        "{:?}",
        app.host_notice
    );
}

/// Another sshub window (or `sshub tunnel delete`) writes to the same store, so
/// this window's snapshot has to be re-read: the deleted tunnel used to sit in
/// the session top bar and the tunnels tab for as long as the window lived.
#[test]
fn a_tunnel_deleted_elsewhere_leaves_this_windows_list_on_the_next_sync() {
    let mut app = test_app(vec![("edge", host("edge"))]);
    let id = app
        .store
        .create_tunnel(&crate::store::NewTunnel {
            host_id: None,
            tunnel_type: crate::store::TunnelType::Local,
            local_port: 5432,
            remote_host: "127.0.0.1".into(),
            remote_port: 5432,
            label: Some("pg".into()),
            auto_connect: false,
        })
        .unwrap();
    app.reload_tunnels().unwrap();
    assert_eq!(app.tunnels.len(), 1);
    app.tunnel_selected = 0;

    // The other window removes the row from the shared SQLite file.
    assert!(app.store.delete_tunnel(id).unwrap());
    assert_eq!(app.tunnels.len(), 1, "our snapshot is still stale");

    app.sync_tunnels_from_store().unwrap();

    assert!(app.tunnels.is_empty());
    assert_eq!(
        app.tunnel_selected, 0,
        "selection clamped to the short list"
    );
}

/// The selection is an index, so a row deleted *above* the cursor in another
/// window used to slide a different tunnel under it — and the next `d` would
/// have deleted that one.
#[test]
fn the_tunnel_selection_follows_its_row_across_a_sync() {
    let mut app = test_app(vec![]);
    for port in [5432u16, 6379, 8080] {
        app.store
            .create_tunnel(&crate::store::NewTunnel {
                host_id: None,
                tunnel_type: crate::store::TunnelType::Local,
                local_port: port,
                remote_host: "127.0.0.1".into(),
                remote_port: port,
                label: Some(format!("t{port}")),
                auto_connect: false,
            })
            .unwrap();
    }
    app.reload_tunnels().unwrap();
    assert_eq!(app.tunnels.len(), 3);

    // Point at a known row, then have "another window" delete a different one.
    let want = app.tunnels[2].id;
    app.tunnel_selected = 2;
    let other = app.tunnels[0].id;
    assert!(app.store.delete_tunnel(other).unwrap());

    app.sync_tunnels_from_store().unwrap();

    assert_eq!(app.tunnels.len(), 2);
    assert_eq!(
        app.tunnels[app.tunnel_selected].id, want,
        "the cursor stayed on the tunnel it was on, not on whatever took its index"
    );
}

/// A bracketed paste has to land in the focused form field: the tunnel form was
/// reported as "cannot paste into the port", which turned out to be the host
/// terminal's mouse paste being swallowed by our mouse capture, not this path.
#[test]
fn a_paste_reaches_the_tunnel_form_port_field() {
    let mut app = test_app(vec![("edge", host("edge"))]);
    app.active_tab = 2;
    app.handle_key(key(KeyCode::Char('a'))).unwrap();
    assert_eq!(app.mode, AppMode::TunnelForm);
    if let Some(f) = app.tunnel_form.as_mut() {
        f.active_field = TunnelFormField::LocalPort;
        f.cursor = 0;
    }
    app.handle_paste("8080").unwrap();
    let f = app.tunnel_form.as_ref().unwrap();
    assert_eq!(f.local_port, "8080", "paste landed: {:?}", f.local_port);
}

/// The tunnel form with `8080` in Local port; `focus` is the field with focus.
fn tunnel_form_with_port(focus: TunnelFormField) -> App {
    let mut app = test_app(vec![("edge", host("edge"))]);
    app.config.appearance.disable_animation = true;
    app.active_tab = 2;
    app.handle_key(key(KeyCode::Char('a'))).unwrap();
    assert_eq!(app.mode, AppMode::TunnelForm);
    let f = app.tunnel_form.as_mut().unwrap();
    f.local_port = "8080".into();
    f.active_field = focus;
    f.cursor = 0;
    app
}

#[test]
fn the_copy_bind_copies_the_focused_field_value() {
    let mut app = tunnel_form_with_port(TunnelFormField::LocalPort);
    let copy = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert!(
        app.is_action(KeyAction::CopySecret, &copy),
        "Ctrl+Y is the bind"
    );
    app.handle_key(copy).unwrap();
    assert_eq!(
        app.host_notice.as_deref(),
        Some("copied 4 chars to clipboard")
    );
    assert_eq!(app.tunnel_form.as_ref().unwrap().local_port, "8080");

    // A field that holds no text leaves the bind to the form.
    app.host_notice = None;
    app.tunnel_form.as_mut().unwrap().active_field = TunnelFormField::Type;
    app.handle_key(copy).unwrap();
    assert_eq!(app.host_notice, None);
}

#[test]
fn a_drag_over_a_form_copies_what_it_covers_and_a_click_focuses_instead() {
    let mut app = tunnel_form_with_port(TunnelFormField::Label);
    let (w, h) = (100u16, 30u16);
    app.terminal_area = ratatui::layout::Rect::new(0, 0, w, h);
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
    term.draw(|f| crate::tui::render(f, &app)).unwrap();
    let buf = term.backend().buffer().clone();
    let (x, y) = (0..h)
        .find_map(|y| {
            let row: String = (0..w).map(|x| buf[(x, y)].symbol()).collect();
            row.find("8080")
                .map(|i| (row[..i].chars().count() as u16, y))
        })
        .expect("the port is on screen");
    let at = |kind, column| MouseEvent {
        kind,
        column,
        row: y,
        modifiers: KeyModifiers::empty(),
    };

    app.handle_mouse(at(MouseEventKind::Down(MouseButton::Left), x))
        .unwrap();
    app.handle_mouse(at(MouseEventKind::Drag(MouseButton::Left), x + 3))
        .unwrap();
    term.draw(|f| crate::tui::render(f, &app)).unwrap();
    assert_eq!(*app.panel_sel_text.borrow(), "8080");
    app.handle_mouse(at(MouseEventKind::Up(MouseButton::Left), x + 3))
        .unwrap();
    assert_eq!(
        app.host_notice.as_deref(),
        Some("copied 4 chars to clipboard")
    );
    assert!(app.panel_sel.is_none());

    app.host_notice = None;
    app.handle_mouse(at(MouseEventKind::Down(MouseButton::Left), x))
        .unwrap();
    term.draw(|f| crate::tui::render(f, &app)).unwrap();
    app.handle_mouse(at(MouseEventKind::Up(MouseButton::Left), x))
        .unwrap();
    assert_eq!(app.host_notice, None, "a click is not a one-cell copy");
    let f = app.tunnel_form.as_ref().unwrap();
    assert_eq!(
        (f.active_field, f.cursor),
        (TunnelFormField::LocalPort, 0),
        "the click focused the field under it"
    );
}

/// The frame `app` draws at 100x30, row by row.
fn screen(app: &mut App) -> String {
    app.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
    term.draw(|f| crate::tui::render(f, app)).unwrap();
    let buf = term.backend().buffer();
    (0..30)
        .map(|y| (0..100).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
        .collect()
}

#[test]
fn the_copy_bind_leaves_the_keygen_passphrase_alone() {
    let mut app = test_app(vec![]);
    app.enter_keygen_form().unwrap();
    let form = app.keygen_form.as_mut().unwrap();
    form.passphrase = "s3cret".into();
    form.comment = "me@box".into();
    form.field = KeygenFormField::Passphrase;
    let copy = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL);

    assert!(
        !screen(&mut app).contains("copy field"),
        "no copy hint on the passphrase"
    );
    app.handle_key(copy).unwrap();
    assert_eq!(app.keygen_notice, None, "the passphrase was not copied");
    assert_eq!(app.keygen_form.as_ref().unwrap().passphrase, "s3cret");

    app.keygen_form.as_mut().unwrap().field = KeygenFormField::Comment;
    assert!(screen(&mut app).contains("Ctrl+Y: copy field"));
    app.handle_key(copy).unwrap();
    assert_eq!(
        app.keygen_notice.as_deref(),
        Some("copied 6 chars to clipboard")
    );
}

#[test]
fn the_host_form_legend_names_the_copy_bind_on_the_fields_it_copies() {
    let mut app = test_app(vec![]);
    app.enter_host_form(None, false).unwrap();
    assert!(
        screen(&mut app).contains("Ctrl+Y: copy field"),
        "on Address"
    );

    app.host_form.as_mut().unwrap().field = HostFormField::Password;
    assert!(
        !screen(&mut app).contains("copy field"),
        "the password field names its secret binds instead"
    );

    app.host_form.as_mut().unwrap().field = HostFormField::Address;
    app.config
        .keybinds
        .set(KeyAction::CopySecret, vec!["F7".into()]);
    assert!(
        screen(&mut app).contains("F7: copy field"),
        "a rebind shows through"
    );
}

#[test]
fn on_the_zoomed_panel_a_drag_copies_and_a_click_copies_nothing() {
    let mut app = test_app(vec![("alpha-node", host("alpha-node"))]);
    app.panel_zoomed = true;
    let (w, h) = (100u16, 30u16);
    app.terminal_area = ratatui::layout::Rect::new(0, 0, w, h);
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
    term.draw(|f| crate::tui::render(f, &app)).unwrap();
    let body =
        crate::tui::dashboard_layout::dashboard_layout_zoomed(app.terminal_area, app.ui_zoom).body;
    let (x, y) = crate::test_support::find_text_from(term.backend().buffer(), "alpha-node", body.y);
    let at = |kind, column| MouseEvent {
        kind,
        column,
        row: y,
        modifiers: KeyModifiers::empty(),
    };

    app.handle_mouse(at(MouseEventKind::Down(MouseButton::Left), x))
        .unwrap();
    app.handle_mouse(at(MouseEventKind::Drag(MouseButton::Left), x + 9))
        .unwrap();
    term.draw(|f| crate::tui::render(f, &app)).unwrap();
    assert_eq!(*app.panel_sel_text.borrow(), "alpha-node");
    app.handle_mouse(at(MouseEventKind::Up(MouseButton::Left), x + 9))
        .unwrap();
    assert_eq!(
        app.host_notice.as_deref(),
        Some("copied 10 chars to clipboard")
    );
    assert!(app.panel_sel.is_none());

    // A press and release without moving is a click, not a one-cell copy.
    app.host_notice = None;
    app.handle_mouse(at(MouseEventKind::Down(MouseButton::Left), x))
        .unwrap();
    term.draw(|f| crate::tui::render(f, &app)).unwrap();
    app.handle_mouse(at(MouseEventKind::Up(MouseButton::Left), x))
        .unwrap();
    assert_eq!(app.host_notice, None);
    assert!(app.panel_sel.is_none());
}

/// A key push whose "ssh" is the `sh -c` script, in its popup the way
/// `push_public_key_to_host` leaves it.
fn key_push_running(script: &str) -> App {
    let mut app = test_app(vec![("edge", host("edge"))]);
    let config = crate::session::SessionConfig {
        hops: Vec::new(),
        argv: vec!["sh".into(), "-c".into(), script.into()],
        display_name: "Push Key to edge".into(),
        meta: crate::session::SessionMeta::default(),
        pending_secret: None,
        key_push_identity: Some("deploy".into()),
        host_name: "edge".into(),
    };
    let session = crate::session::Session::spawn(config, (24, 80), None).unwrap();
    app.key_push = Some(KeyPush {
        identity: "deploy".into(),
        host: "edge".into(),
        started: std::time::Instant::now(),
        session: Some(session),
        state: KeyPushState::Running,
        user: None,
        via: "direct".into(),
    });
    app.mode = AppMode::KeyPush;
    app
}

/// Poll like the event loop until the push leaves `Running`.
fn settle_key_push(app: &mut App) -> KeyPushState {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        app.poll_key_push();
        let state = app.key_push.as_ref().unwrap().state.clone();
        if state != KeyPushState::Running {
            return state;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "key push never settled"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Petr: a key push must not open a TTY that ends in "exit 0: succeeded".
/// The outcome shows in the popup, no tab appears, Enter returns to the list.
#[test]
fn key_push_reports_its_outcome_in_a_popup_without_a_session_tab() {
    for (script, want, text) in [
        (
            "exit 0",
            KeyPushState::Installed,
            "Key deploy installed on edge",
        ),
        (
            "echo 'sshub: key already present' >&2",
            KeyPushState::AlreadyPresent,
            "already present on edge",
        ),
    ] {
        let mut app = key_push_running(script);
        assert_eq!(settle_key_push(&mut app), want, "{script}");
        assert!(app.sessions.is_empty(), "no terminal tab for a key push");
        assert!(app.key_push.as_ref().unwrap().session.is_none());
        assert!(screen(&mut app).contains(text), "{script}");

        app.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(app.mode, AppMode::Normal);
        assert!(app.key_push.is_none());
    }
}

/// A failed push says why in words, not as an exit code.
#[test]
fn key_push_failure_shows_the_reason_not_the_exit_code() {
    let mut app = key_push_running(
        "echo 'ssh: connect to host edge port 22: Connection timed out' >&2; exit 255",
    );
    let KeyPushState::Failed(reason) = settle_key_push(&mut app) else {
        panic!("expected a failure");
    };
    assert!(reason.contains("Connection timed out"), "{reason}");
    assert!(!reason.contains("255"), "{reason}");
    assert!(app.sessions.is_empty());
}

/// Esc while the push runs kills ssh and says it was cancelled.
#[test]
fn esc_cancels_a_running_key_push() {
    let mut app = key_push_running("sleep 30");
    app.poll_key_push();
    app.handle_key(key(KeyCode::Esc)).unwrap();
    let push = app.key_push.as_ref().unwrap();
    assert_eq!(push.state, KeyPushState::Cancelled);
    assert!(push.session.is_none(), "the ssh child is dropped (killed)");
    assert_eq!(app.mode, AppMode::KeyPush, "the popup says so first");
    app.handle_key(key(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, AppMode::Normal);
}

/// A prompt sshub cannot answer flips the popup to "needs input" instead of
/// hanging; Enter hands the live ssh to a terminal tab to answer it.
#[test]
fn key_push_waiting_on_a_prompt_offers_a_terminal_tab() {
    let mut app = key_push_running("printf 'deploy@edge password: '; read x");
    assert_eq!(settle_key_push(&mut app), KeyPushState::NeedsInput);
    assert!(app.sessions.is_empty());

    app.handle_key(key(KeyCode::Enter)).unwrap();
    assert!(app.key_push.is_none());
    assert_eq!(app.sessions.len(), 1);
    assert_eq!(app.active_session, Some(0));
    assert_eq!(app.mode, AppMode::Session);
    assert_eq!(app.sessions[0].key_push_identity.as_deref(), Some("deploy"));
}

/// ~20 identities need a filter: typed letters narrow the push-key identity
/// list, arrows stay navigation, and Enter on an empty match keeps it open.
#[test]
fn push_key_identity_picker_filters_by_typed_query() {
    let mut app = test_app(vec![("web", host("web"))]);
    for (i, name) in ["alpha", "bravo"].iter().enumerate() {
        app.store
            .create_identity(&crate::store::NewIdentity {
                name: (*name).into(),
                username: None,
                private_key: Some(std::path::PathBuf::from(format!("~/.ssh/{name}"))),
                certificate: None,
                sort_order: i as i32,
                has_password: false,
            })
            .unwrap();
    }
    app.trigger_push_key_from_hosts().unwrap();
    assert_eq!(app.mode, AppMode::PushKeyIdentityPicker);
    for c in "brv".chars() {
        app.handle_key(key_char(c)).unwrap();
    }
    let names: Vec<&str> = app
        .push_key_identity_matches()
        .iter()
        .map(|i| i.name.as_str())
        .collect();
    assert_eq!(names, ["bravo"]);

    app.handle_key(key_char('z')).unwrap();
    assert!(app.push_key_identity_matches().is_empty());
    app.handle_key(key(KeyCode::Enter)).unwrap();
    assert_eq!(
        app.mode,
        AppMode::PushKeyIdentityPicker,
        "no match: stays open"
    );
}

/// Keygen's default target skips names already taken in the directory.
#[test]
fn keygen_default_name_skips_existing_keys() {
    let dir = tempfile::tempdir().unwrap();
    let stem = "id_ed25519_sshub";
    assert_eq!(crate::app::keygen::free_key_name(dir.path(), stem), stem);
    std::fs::write(dir.path().join(stem), "").unwrap();
    std::fs::write(dir.path().join(format!("{stem}_2.pub")), "").unwrap();
    assert_eq!(
        crate::app::keygen::free_key_name(dir.path(), stem),
        "id_ed25519_sshub_3"
    );
}

/// A failed passphrase store must stay on screen, not be replaced by "success".
#[test]
fn keygen_reports_a_failed_passphrase_store() {
    if std::process::Command::new("ssh-keygen")
        .arg("-V")
        .output()
        .is_err()
    {
        eprintln!("skipping: ssh-keygen missing");
        return;
    }
    struct Locked;
    impl crate::credentials::PasswordStore for Locked {
        fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
            Ok(None)
        }
        fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
            Err(anyhow::anyhow!("keyring locked"))
        }
        fn delete(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }
    let mut app = test_app_with_store(vec![], Box::new(Locked));
    let dir = tempfile::tempdir().unwrap();
    app.enter_keygen_form().unwrap();
    let form = app.keygen_form.as_mut().unwrap();
    form.passphrase = "s3cret-pass".into();
    form.target_path = dir.path().join("k").to_string_lossy().into_owned();
    app.save_keygen_form().unwrap();

    let notice = app.identity_notice.clone().unwrap_or_default();
    assert!(notice.contains("storing the passphrase failed"), "{notice}");
    let identity = app.store.get_identity_by_name("k").unwrap().unwrap();
    assert!(
        !identity.has_password,
        "flagged without a stored passphrase"
    );
}

/// #8/#20: the tunnel form refuses a tunnel with no SSH server or a garbage
/// destination port (error on the form, focus on the field), and a blank
/// destination port forwards to the local port number.
#[test]
fn tunnel_form_requires_a_server_and_defaults_the_dest_port() {
    let mut app = tunnel_form_with_port(TunnelFormField::Label);
    let host_id = app
        .store
        .create_host(&crate::store::NewHost::launcher("edge-db", "10.0.0.9"))
        .unwrap()
        .id;

    app.handle_key(key(KeyCode::F(2))).unwrap();
    assert_eq!(app.mode, AppMode::TunnelForm, "no server: refused");
    assert_eq!(app.tunnel_notice.as_deref(), Some("Pick an SSH server"));
    assert_eq!(
        app.tunnel_form.as_ref().unwrap().active_field,
        TunnelFormField::Host
    );

    let f = app.tunnel_form.as_mut().unwrap();
    f.host_id = Some(host_id);
    f.remote_port = "pg".into();
    app.handle_key(key(KeyCode::F(2))).unwrap();
    assert_eq!(app.mode, AppMode::TunnelForm, "garbage port: refused");
    assert_eq!(
        app.tunnel_notice.as_deref(),
        Some("Invalid destination port")
    );
    assert!(app.store.list_tunnels().unwrap().is_empty());

    app.tunnel_form.as_mut().unwrap().remote_port.clear();
    app.handle_key(key(KeyCode::F(2))).unwrap();
    assert_eq!(app.mode, AppMode::Normal);
    assert_eq!(app.store.list_tunnels().unwrap()[0].remote_port, 8080);
}

/// An identity saved without a name is named after its key file, else its user.
#[test]
fn identity_without_name_defaults_to_key_stem_then_user() {
    let mut app = test_app(vec![]);
    app.active_tab = 3;
    app.enter_identity_form(None).unwrap();
    app.identity_form.as_mut().unwrap().private_key = "/nonexistent/sshub/id_work".into();
    app.save_identity_form().unwrap();
    assert_eq!(app.mode, AppMode::Normal, "{:?}", app.identity_notice);
    assert!(app.identities.iter().any(|i| i.name == "id_work"));

    app.enter_identity_form(None).unwrap();
    app.identity_form.as_mut().unwrap().username = "deploy".into();
    app.save_identity_form().unwrap();
    assert!(app.identities.iter().any(|i| i.name == "deploy"));

    app.enter_identity_form(None).unwrap();
    app.save_identity_form().unwrap();
    assert_eq!(app.mode, AppMode::IdentityForm, "nothing to name it after");
}

/// Enter on the Keys tab edits the selected identity instead of doing nothing.
#[test]
fn enter_on_keys_tab_edits_the_selected_identity() {
    let mut app = test_app(vec![]);
    let created = app
        .store
        .create_identity(&crate::store::NewIdentity {
            name: "work".into(),
            username: Some("deploy".into()),
            private_key: None,
            certificate: None,
            sort_order: 0,
            has_password: false,
        })
        .unwrap();
    app.reload_identities().unwrap();
    app.active_tab = 3;
    app.identity_selected = app
        .identities
        .iter()
        .position(|i| i.id == created.id)
        .unwrap();
    app.handle_key(key(KeyCode::Enter)).unwrap();
    assert_eq!(app.mode, AppMode::IdentityForm);
    assert_eq!(app.identity_form.as_ref().unwrap().id, Some(created.id));
}
