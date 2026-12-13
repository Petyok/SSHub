pub mod app;
pub mod broadcast;
pub mod cli;
pub mod command_safety;
pub mod config;
pub mod credentials;
pub mod hosts;
pub mod import;
pub mod keybinds;
pub mod known_hosts;
pub mod log_browser;
pub mod map;
pub mod metadata;
pub mod osc52;
pub mod osinfo;
pub mod ping;
pub mod profile;
pub mod search;
pub mod secure_fs;
pub mod session;
pub mod session_log;
pub mod session_transport;
pub mod sftp;
pub mod ssh;
pub mod store;
pub mod suggestions;
/// Shared allocation counter for tests; only one `#[global_allocator]` may
/// exist per binary, so every allocation-free proof shares this module.
#[cfg(test)]
pub(crate) mod test_alloc;
/// Neutral in-memory fixtures shared by the renderer tests.
#[cfg(test)]
pub(crate) mod test_support;
pub mod text_input;
pub mod theme;
pub mod tui;
pub mod tunnel;
pub mod update;
pub mod watcher;

pub use app::{
    App, AppDeps, AppMode, AuditFilter, AuditRange, DetailEditField, HostDetailEdit, HostEntry,
    HostFormEdit, HostFormField, HostGroupSection, IdentityFormEdit, IdentityFormField, SortMode,
    UNGROUPED_LABEL,
};
pub use config::AppConfig;
pub use metadata::HostMetadata;
pub use ssh::{export_launcher_hosts, import_ssh_config, HostResolver, ImportReport, SshHost};
pub use store::{
    AuthEvent, DeleteHostOutcome, DeleteIdentityOutcome, HostGroup, HostSource, Identity,
    IdentityUpdate, LauncherStore, ManagedHost, NewHost, NewHostGroup, NewIdentity,
};
pub use watcher::WatchEvent;

use std::io::{stdout, IsTerminal};
use std::panic;
use std::sync::Once;
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyModifiers,
};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use ratatui::backend::{CrosstermBackend, TestBackend};
use ratatui::Terminal;

const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// What [`purge_profile_database`] did.
#[derive(Debug, Default)]
pub struct PurgeReport {
    /// The database files actually removed.
    pub removed: Vec<std::path::PathBuf>,
    /// Secret entries cleared: one per host and identity row (absent ones
    /// included, a delete of nothing succeeds). Zero when the keyring was not
    /// reachable: only `credentials.json` was cleaned, a warning says so.
    pub secrets_deleted: usize,
    /// What the purge could not clean up, for the user to read.
    pub warnings: Vec<String>,
}

/// Delete the launcher database (and any SQLite sidecar files) of `profile`.
///
/// Only the SSHub-managed database is touched — `~/.ssh/config` and the hosts
/// imported from it are left alone, and they reappear on the next launch.
/// Stored secrets of the database's hosts and identities are deleted first.
pub fn purge_profile_database(profile: &profile::ProfilePaths) -> Result<PurgeReport> {
    purge_profile_database_with(profile, || credentials::open_profile_store(profile))
}

/// [`purge_profile_database`] with the credential store opener injected. It is
/// called only when there are secrets to delete: opening probes the keyring,
/// which can block on a locked collection.
pub fn purge_profile_database_with(
    profile: &profile::ProfilePaths,
    open_store: impl FnOnce() -> credentials::OpenedStore,
) -> Result<PurgeReport> {
    let base = profile.launcher_db();
    let mut report = PurgeReport::default();
    // Keys are `host:<id>`; a fresh database restarts its ids at 1, so a kept
    // secret would silently attach to whichever new row reuses the id. A failed
    // delete stops the purge while the ids are still known.
    match profile::db_credential_keys(&base) {
        Ok(keys) if keys.is_empty() => {}
        Ok(keys) => {
            let opened = open_store();
            if let Some(e) = &opened.migration_error {
                report.warnings.push(format!("{e:#}"));
            }
            if !opened.keyring {
                report.warnings.push(
                    "the OS keyring is not reachable from this session: secrets were deleted from \
                     credentials.json only, any keyring entries of this profile are left"
                        .into(),
                );
            }
            for key in &keys {
                opened
                    .store
                    .delete(key)
                    .with_context(|| format!("remove stored secret {key}"))?;
            }
            // What the migration could not move is still in credentials.json,
            // where the next start would move it onto a reused id.
            if opened.migration_error.is_some() {
                use credentials::PasswordStore;
                let fallback = credentials::fallback_store(profile);
                for key in &keys {
                    fallback
                        .delete(key)
                        .with_context(|| format!("remove stored secret {key} from the fallback"))?;
                }
            }
            if opened.keyring {
                report.secrets_deleted = keys.len();
            }
        }
        Err(e) => report.warnings.push(format!(
            "could not read the database to find its stored secrets ({e:#}); saved passwords \
             of its hosts and identities were left in the credential store"
        )),
    }
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = if suffix.is_empty() {
            base.clone()
        } else {
            let mut s = base.clone().into_os_string();
            s.push(suffix);
            std::path::PathBuf::from(s)
        };
        if path.exists() {
            std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
            report.removed.push(path);
        }
    }
    Ok(report)
}

/// Run the application (entry point for the binary).
pub fn run() -> Result<()> {
    run_with(profile::StartupOptions::default())
}

/// Run with parsed global startup flags (`--profile`, `--manage-profiles`).
pub fn run_with(opts: profile::StartupOptions) -> Result<()> {
    if std::env::var("SSHUB_DRY_RUN").is_ok() || std::env::var("SSH_LAUNCHER_DRY_RUN").is_ok() {
        return Ok(());
    }
    run_app_with(opts)
}

/// Load config, build [`App`], and run the main event loop.
pub fn run_app() -> Result<()> {
    run_app_with(profile::StartupOptions::default())
}

/// Startup flow: resolve the profile (picker when several exist), load its
/// config, build the [`App`], run the dashboard.
///
/// ```text
/// parse global flags -> terminal -> intro splash -> profile picker (if any)
///   -> load profile config -> App::new_with_profile -> dashboard
/// ```
pub fn run_app_with(opts: profile::StartupOptions) -> Result<()> {
    let auto_quit = std::env::var("SSHUB_AUTO_QUIT")
        .or_else(|_| std::env::var("SSH_LAUNCHER_AUTO_QUIT"))
        .ok();

    // The picker is a terminal UI; without one (CI smoke, piped commands) the
    // last-used profile is selected silently.
    let interactive = stdout().is_terminal() && auto_quit.is_none();
    let startup = profile::resolve_startup(&opts, interactive)?;

    let mut session: Option<TerminalSession> = None;
    let mut splash_done = false;
    let paths = match startup {
        profile::Startup::Silent(paths) => paths,
        profile::Startup::Picker { roots, state } => {
            let mut s = setup_terminal()?;
            let default_theme = crate::theme::registry::ThemeRegistry::builtins(
                crate::theme::model::ValidationMode::Strict,
            )?
            .resolved(&crate::theme::model::ThemeId::parse("default")?)
            .expect("the embedded default theme exists");
            if profile::picker_animation_enabled(&roots, &state) {
                run_animation(&mut s.terminal, &default_theme)?;
            }
            splash_done = true;
            let picker = profile::picker::ProfilePicker::new(roots.clone(), state);
            match run_picker_loop(&mut s.terminal, picker, roots, &default_theme)? {
                Some(paths) => {
                    session = Some(s);
                    paths
                }
                None => return Ok(()), // Esc: cancel startup cleanly
            }
        }
    };

    let mut app = load_profile_app(&paths)?;
    record_last_used(&paths);

    if !stdout().is_terminal() {
        return run_headless_loop(&mut app, auto_quit.as_deref());
    }
    // Interactive runs only: smoke tests and CI never reach the network.
    if auto_quit.is_none() && app.config.updates.check {
        app.start_update_check(false);
    }

    run_terminal_loop(&mut app, auto_quit.as_deref(), session, splash_done)
}

/// Persist the launched profile as last-used (drives the next picker cursor).
/// Best-effort: a failure here must not block startup.
fn record_last_used(paths: &profile::ProfilePaths) {
    if paths.compat {
        return;
    }
    let _ = profile::set_last_used(&paths.data_root, &paths.id);
}

fn load_profile_app(paths: &profile::ProfilePaths) -> Result<App> {
    let config = config::load_config_at(&paths.config_file)?;
    let mut app = App::new_with_profile(config, paths.clone())?;
    attach_config_watcher(&mut app, &paths.ssh_config)?;
    Ok(app)
}

/// Prepare the replacement before dropping any of the current workspace.
/// The loader seam keeps the transaction testable without SSH or OS keyring I/O.
fn apply_pending_profile(
    app: &mut App,
    load: impl FnOnce(&profile::ProfilePaths) -> Result<App>,
) -> bool {
    let Some(paths) = app.pending_profile.take() else {
        return false;
    };
    let candidate = if let Some(message) = app.profile_switch_blocker() {
        Err(anyhow::anyhow!(message))
    } else {
        load(&paths)
    };
    match candidate {
        Ok(mut candidate) => {
            candidate.terminal_area = app.terminal_area;
            candidate.dashboard_at = Some(std::time::Instant::now());
            // The release check is about the binary, not the profile.
            candidate.update = std::mem::take(&mut app.update);
            *app = candidate;
            record_last_used(&paths);
            true
        }
        Err(error) => {
            let message = format!("Cannot switch profiles: {error:#}");
            if let Some(picker) = app.profile_picker.as_mut() {
                picker.set_error(message);
            } else {
                app.host_notice = Some(message);
                app.host_notice_at = Some(std::time::Instant::now());
            }
            false
        }
    }
}

fn attach_config_watcher(app: &mut App, ssh_config: &std::path::Path) -> Result<()> {
    if !ssh_config.exists() {
        return Ok(());
    }
    match watcher::spawn_config_watcher(ssh_config) {
        Ok(rx) => app.set_watcher_rx(rx),
        Err(err) => eprintln!("warning: config watcher disabled: {err:#}"),
    }
    Ok(())
}

/// Play the intro animation until the user dismisses it.
/// Raw-mode terminal + alternate screen, used by both the picker session and
/// the dashboard loop.
struct TerminalSession {
    terminal: Terminal<CrosstermBackend<std::io::Stdout>>,
    _guard: TerminalGuard,
}

fn setup_terminal() -> Result<TerminalSession> {
    enable_raw_mode()?;
    // Armed before anything else can fail: an early `?` below must still
    // leave the shell's terminal usable.
    let guard = TerminalGuard::new();
    stdout().execute(EnterAlternateScreen)?;
    stdout().execute(EnableMouseCapture)?;
    // Deliver pastes as a single Event::Paste blob instead of per-key events,
    // so multi-line content doesn't fire Enter mid-field.
    stdout().execute(EnableBracketedPaste)?;
    let terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    install_panic_hook();
    Ok(TerminalSession {
        terminal,
        _guard: guard,
    })
}

/// Event loop for the profile picker. Returns the launched profile, or `None`
/// when the user cancelled startup.
fn run_picker_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    mut picker: profile::picker::ProfilePicker,
    roots: profile::RootDirs,
    theme: &crate::theme::model::ResolvedTheme,
) -> Result<Option<profile::ProfilePaths>> {
    loop {
        terminal.draw(|frame| picker.render(frame, theme))?;
        let event = event::read()?;
        let key = match event {
            Event::Key(key) => key,
            Event::Paste(text) => {
                picker.handle_paste(&text);
                continue;
            }
            _ => continue,
        };
        match picker.handle_key(key)? {
            profile::picker::PickerOutcome::Continue => {}
            profile::picker::PickerOutcome::Quit => return Ok(None),
            profile::picker::PickerOutcome::Launch(record) => {
                crate::profile::require_profile_dir(&roots, &record)?;
                let ssh_config = crate::profile::ssh_config_path_for_profile(&roots, &record)?;
                let paths = profile::profile_paths(&roots, &record, ssh_config);
                return Ok(Some(paths));
            }
        }
    }
}

/// Play the intro animation until the user dismisses it.
fn run_animation<B: ratatui::backend::Backend + std::io::Write>(
    terminal: &mut Terminal<B>,
    theme: &crate::theme::model::ResolvedTheme,
) -> Result<()>
where
    // ratatui 0.30 made Backend::Error an associated type with no auto
    // bounds; anyhow's `?` needs it Send + Sync + 'static.
    B::Error: Send + Sync + 'static,
{
    let size = terminal.size()?;
    let state = tui::animation::AnimationState::new(size.width, size.height);

    loop {
        terminal.draw(|frame| state.render(frame, theme))?;
        if event::poll(Duration::from_millis(33))? {
            if let Event::Key(key) = event::read()? {
                match key.code {
                    KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Esc | KeyCode::Char('q') => {
                        break;
                    }
                    _ => {}
                }
            }
        }
        // After animation completes, keep rendering (blinking elements)
        // but only Enter/Space/Esc/q will exit the loop above.
    }
    Ok(())
}

fn run_terminal_loop(
    app: &mut App,
    auto_quit: Option<&str>,
    session: Option<TerminalSession>,
    splash_done: bool,
) -> Result<()> {
    let mut session = match session {
        Some(session) => session,
        None => setup_terminal()?,
    };
    let terminal = &mut session.terminal;

    // Run startup animation (skip in CI/headless, when disabled in config, or
    // when the profile picker session already played it before the dashboard).
    if !splash_done && auto_quit.is_none() && !app.config.appearance.disable_animation {
        run_animation(terminal, app.theme())?;
    }

    // The dashboard fades up from here, over the intro animation it replaces.
    app.dashboard_at = Some(std::time::Instant::now());

    loop {
        let sz = terminal.size()?;
        app.terminal_area = ratatui::layout::Rect::new(0, 0, sz.width, sz.height);

        // Drain every session's PTY this frame so background tabs accumulate
        // output and don't fall behind. Each session on screen follows the
        // grid of the pane it is drawn in; one out of view keeps its last size
        // and is resized once when shown again. `Session::resize` is a no-op
        // for an unchanged size, so asking every frame costs nothing.
        app.sync_panes();
        let grids = app.session_grids();
        let mut diag_entries: Vec<(String, String)> = Vec::new();
        let mut newly_connected: Vec<String> = Vec::new();
        let mut key_push_events = Vec::new();
        for (s, grid) in app.sessions.iter_mut().zip(grids) {
            let was_connected = s.is_connected();
            s.drain();
            if s.phase.is_terminal() && !s.logged_exit {
                s.logged_exit = true;
                if let Some(ref identity_name) = s.key_push_identity {
                    let status = match &s.phase {
                        crate::session::SessionPhase::Exited { status, .. } => status.clone(),
                        _ => "fail".to_string(),
                    };
                    key_push_events.push((
                        s.host_name.clone(),
                        s.meta.user.clone(),
                        s.meta.proxy_jump.clone(),
                        identity_name.clone(),
                        status,
                    ));
                }
            }
            if let Some(grid) = grid {
                s.resize(grid);
            }
            if s.is_connected() && !was_connected {
                newly_connected.push(s.display_name.clone());
            }
        }
        app.poll_authentication();
        app.poll_key_push();

        // Every session's PTY was drained above, but only the one on screen may
        // put an OSC 52 write on the host clipboard; the rest is dropped now
        // rather than queued for whenever that tab is brought to the front.
        // Runs before diagnostics are collected so a failed relay reaches the
        // log in this frame — a session closing right after would lose it.
        app.relay_visible_session_clipboard();

        for s in app.sessions.iter_mut() {
            let connected = s.is_connected();
            for line in s.take_diagnostics() {
                // Handshake diagnostics only; after connect keep session-exit
                // lines and anything else the session itself reports.
                if crate::session::keep_diagnostic(&line, connected) {
                    diag_entries.push((s.display_name.clone(), line));
                }
            }
        }

        for (host_name, user, proxy_jump, identity_name, status) in key_push_events {
            let db_status = if status == "success" { "ok" } else { "fail" };
            let note = if status == "success" {
                format!("pushed public key '{}' to host", identity_name)
            } else {
                format!(
                    "failed to push public key '{}' to host ({})",
                    identity_name, status
                )
            };
            let username = user.as_deref();
            let via = proxy_jump.as_deref().unwrap_or("direct");
            let _ = app
                .store()
                .log_auth_event(&host_name, username, via, db_status, &note, None);
        }
        for host_name in newly_connected {
            app.clear_ssh_log_for_host(&host_name);
        }
        for (host_name, line) in diag_entries {
            app.push_ssh_log(crate::ssh::probe::SshLogEntry {
                host_name,
                line,
                level: crate::ssh::probe::LogLevel::Info,
                timestamp: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64,
            });
        }
        // Promote `mode` from Connecting → Session once the visible tab's
        // child has produced output, so Esc-cancel semantics flip correctly.
        if let Some(active) = app.active_session() {
            if matches!(active.phase, session::SessionPhase::Running { .. })
                && app.mode == AppMode::Connecting
            {
                app.mode = AppMode::Session;
            }
        }

        // Mouse capture stays on continuously so the scroll wheel always
        // reaches sshub (driving scrollback when the remote isn't using the
        // mouse, or forwarded into the remote when vim/htop/fzf have asked
        // for mouse via DECSET). Selection works via kitty's built-in
        // override: holding Shift while dragging bypasses the app's mouse
        // capture for native text selection.

        app.refresh_agent_info();
        terminal.draw(|frame| tui::render(frame, app))?;

        if auto_quit.is_some() {
            apply_auto_quit(app, auto_quit)?;
            break;
        }

        poll_keys_and_watcher(app)?;
        apply_pending_profile(app, load_profile_app);

        if app.should_quit {
            app.shutdown_all();
            break;
        }
    }

    Ok(())
}

fn run_headless_loop(app: &mut App, auto_quit: Option<&str>) -> Result<()> {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|frame| tui::render(frame, app))?;

    match auto_quit {
        Some(mode) => {
            apply_auto_quit(app, Some(mode))?;
            Ok(())
        }
        None => anyhow::bail!(
            "sshub requires an interactive terminal (use --dry-run or SSHUB_AUTO_QUIT for CI smoke)"
        ),
    }
}

fn apply_auto_quit(app: &mut App, auto_quit: Option<&str>) -> Result<()> {
    match auto_quit {
        Some("q") => {
            app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::empty()))?;
            // 'q' may raise the quit-confirmation dialog; confirm it.
            if app.mode == AppMode::ConfirmQuit {
                app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::empty()))?;
            }
            if !app.should_quit {
                anyhow::bail!("auto-quit with 'q' did not set should_quit");
            }
        }
        Some(_) => {}
        None => {}
    }
    Ok(())
}

fn poll_keys_and_watcher(app: &mut App) -> Result<()> {
    // While a panel animation is playing, shorten the poll window so the render
    // loop redraws at ~60fps and the slide is smooth; otherwise idle at 20fps.
    let poll_window = if app.animating() {
        std::time::Duration::from_millis(16)
    } else {
        POLL_INTERVAL
    };
    if event::poll(poll_window)? {
        // Drain everything already queued: one event per 50ms frame makes
        // paste into an embedded session crawl at ~20 chars/sec.
        loop {
            match event::read()? {
                Event::Key(key) => app.handle_key(key)?,
                Event::Mouse(mouse) => app.handle_mouse(mouse)?,
                Event::Paste(text) => app.handle_paste(&text)?,
                _ => {}
            }
            if app.should_quit
                || app.pending_profile.is_some()
                || !event::poll(std::time::Duration::ZERO)?
            {
                break;
            }
        }
    }

    let mut config_changed = false;
    if let Some(rx) = app.watcher_rx.as_ref() {
        while rx.try_recv().is_ok() {
            config_changed = true;
        }
    }
    if config_changed {
        app.reload_hosts()?;
    }

    app.poll_test_run();

    // Drain ping results from background worker
    if let Some(rx) = app.ping_rx.as_ref() {
        while let Ok(result) = rx.try_recv() {
            let entry = app.ping_data.entry(result.host_name.clone()).or_default();
            match result.latency_ms {
                Some(ms) => {
                    // Drop a trailing unreachable marker when the host recovers.
                    if entry.last() == Some(&crate::ping::PING_UNREACHABLE) {
                        entry.clear();
                    }
                    entry.push(ms);
                    if entry.len() > 30 {
                        entry.remove(0);
                    }
                }
                None => {
                    entry.push(crate::ping::PING_UNREACHABLE);
                    if entry.len() > 30 {
                        entry.remove(0);
                    }
                }
            }
        }
    }

    // Drain SFTP worker events. Collect first (borrowing `sftp_rx`), drop the
    // borrow, then apply — `apply_sftp_event` needs `&mut app`.
    if let Some(rx) = app.sftp_rx.as_ref() {
        let events: Vec<crate::sftp::SftpEvent> =
            std::iter::from_fn(|| rx.try_recv().ok()).collect();
        for ev in events {
            app.apply_sftp_event(ev);
        }
    }

    // Drain the left pane's worker, when it is browsing a second server.
    if let Some(rx) = app.sftp_rx2.as_ref() {
        let events: Vec<crate::sftp::SftpEvent> =
            std::iter::from_fn(|| rx.try_recv().ok()).collect();
        for ev in events {
            app.apply_sftp_event_left(ev);
        }
    }

    // Drain OS auto-detect results from background worker
    if let Some(rx) = app.os_detect_rx.as_ref() {
        // Collect first: `app` is borrowed by `rx` here, so we can't call the
        // store.update_host + reload_hosts path inline.
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        for ev in events {
            app.apply_os_detect(ev)?;
        }
    }

    app.poll_update();

    // Drive the live broadcast run (drain worker events, settle/dismiss panel).
    app.tick_broadcast()?;

    // Check tunnel health and drive keep-alive reconnects.
    let _ = app.tick_tunnels();

    // Drive selection edge-autoscroll: a drag held past the top/bottom edge
    // keeps scrolling even when the mouse isn't moving (no drag events fire).
    if let Some(session) = app.active_session_mut() {
        session.selection_autoscroll_tick();
    }

    // Refresh auth events cache periodically
    app.refresh_auth_cache();

    // Arm tab-switch / popup slides for ANY mode or tab change this tick (#35).
    // Must run AFTER the background event drains (SFTP / OS-detect / broadcast),
    // not just after key handling: a mode change from e.g. an SFTP ConnectFailed
    // event must stamp `mode_entered_at` in the same tick, or the next frame
    // renders the popup at rest (a center flash) before the open slide starts.
    app.detect_tab_switch();

    Ok(())
}

struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    fn new() -> Self {
        Self { active: true }
    }

    fn restore(&mut self) -> Result<()> {
        if self.active {
            let _ = stdout().execute(DisableBracketedPaste);
            let _ = stdout().execute(DisableMouseCapture);
            disable_raw_mode()?;
            stdout().execute(LeaveAlternateScreen)?;
            self.active = false;
        }
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn install_panic_hook() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let default_hook = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = stdout().execute(LeaveAlternateScreen);
            default_hook(info);
        }));
    });
}

#[cfg(test)]
pub(crate) mod test_env {
    use std::sync::{Mutex, MutexGuard};

    /// Serializes tests that mutate the process-global `$HOME`. Environment
    /// variables are shared across the whole test binary and cargo runs tests in
    /// parallel, so concurrent setters corrupted each other's `$HOME` mid-test
    /// (a flaky `keyfile`/`resolver` failure that surfaced on macOS). Hold the
    /// returned guard for the entire test body.
    static HOME_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn lock_home() -> MutexGuard<'static, ()> {
        HOME_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::MetadataStore;

    #[test]
    fn host_entry_pairs_host_and_metadata() {
        let entry = HostEntry::new(SshHost::new("web"));
        assert_eq!(entry.name(), "web");
        if let HostEntry::Legacy { meta, .. } = &entry {
            assert_eq!(meta.host_name, "web");
        } else {
            panic!("expected legacy entry");
        }
    }

    #[test]
    fn shared_contracts_compile() {
        use std::fs;
        use std::path::PathBuf;
        use std::sync::Arc;

        use crate::app::AppDeps;

        use crate::store::LauncherStore;

        struct FixtureResolver {
            config_path: PathBuf,
            ssh_g_dir: PathBuf,
        }

        impl HostResolver for FixtureResolver {
            fn list_hosts(&self) -> anyhow::Result<Vec<String>> {
                let content = fs::read_to_string(&self.config_path)?;
                Ok(ssh::parse_host_aliases(&content))
            }

            fn resolve_host(&self, name: &str) -> anyhow::Result<SshHost> {
                let path = self.ssh_g_dir.join(format!("{name}.txt"));
                let output = fs::read_to_string(&path)?;
                Ok(ssh::parse_ssh_g_output(name, &output))
            }
        }

        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let resolver = FixtureResolver {
            config_path: root.join("tests/fixtures/ssh_config"),
            ssh_g_dir: root.join("tests/fixtures/ssh_g"),
        };
        let metadata: Arc<dyn MetadataStore> = Arc::new(metadata::MetadataDb::default());
        let mut app = App::new_with_deps(
            AppConfig::default(),
            AppDeps {
                resolver: Box::new(resolver),
                metadata: Arc::clone(&metadata),
                store: Arc::new(LauncherStore::open_in_memory().unwrap()),
                password_store: Box::new(crate::credentials::NoopPasswordStore),
            },
        );
        app.reload_hosts().unwrap();
        assert!(!app.hosts.is_empty());

        let _: Box<dyn HostResolver> = Box::new(ssh::SshConfigResolver::default());
        let _: Box<dyn MetadataStore> = Box::new(metadata::MetadataDb::default());
    }

    // Minimal resolver that returns no hosts
    struct NoopResolver;
    impl crate::ssh::HostResolver for NoopResolver {
        fn list_hosts(&self) -> anyhow::Result<Vec<String>> {
            Ok(vec![])
        }
        fn resolve_host(&self, _name: &str) -> anyhow::Result<crate::ssh::SshHost> {
            anyhow::bail!("no hosts")
        }
    }

    #[test]
    fn headless_auto_quit_q_sets_should_quit() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(
            crate::store::LauncherStore::open(dir.path().join("launcher.db")).unwrap(),
        );
        let metadata: std::sync::Arc<dyn MetadataStore> =
            std::sync::Arc::new(crate::metadata::MetadataDb::default());
        let app_deps = crate::app::AppDeps {
            resolver: Box::new(NoopResolver),
            metadata,
            store,
            password_store: Box::new(crate::credentials::NoopPasswordStore),
        };
        let mut app = crate::app::App::new_with_deps(crate::config::AppConfig::default(), app_deps);
        run_headless_loop(&mut app, Some("q")).unwrap();
        assert!(app.should_quit);
    }

    fn file_store(dir: &tempfile::TempDir) -> credentials::OpenedStore {
        credentials::OpenedStore {
            store: Box::new(credentials::FilePasswordStore::new(
                dir.path().join("secrets.json"),
            )),
            keyring: true,
            migration_error: None,
        }
    }

    fn compat_profile(dir: &tempfile::TempDir) -> profile::ProfilePaths {
        let roots = profile::RootDirs {
            data_root: dir.path().to_path_buf(),
            config_root: dir.path().to_path_buf(),
            compat: true,
        };
        profile::compat_paths(&roots, dir.path().join("ssh_config"))
    }

    /// A database that cannot be read cannot name its secrets: the purge says
    /// so instead of reporting them deleted, and never opens the store.
    #[test]
    fn purge_of_an_unreadable_database_warns_about_its_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let paths = compat_profile(&dir);
        std::fs::write(paths.launcher_db(), b"not a database").unwrap();
        let report =
            purge_profile_database_with(&paths, || panic!("nothing to delete: no store")).unwrap();
        assert_eq!(report.removed, [paths.launcher_db()]);
        assert_eq!(report.secrets_deleted, 0);
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    }

    /// Without the keyring only `credentials.json` is cleaned: the purge warns
    /// and does not also claim the secrets were deleted.
    #[test]
    fn purge_without_the_keyring_warns_instead_of_claiming_deletion() {
        use crate::store::{LauncherStore, NewHost};
        let dir = tempfile::tempdir().unwrap();
        let paths = compat_profile(&dir);
        LauncherStore::open(paths.launcher_db())
            .unwrap()
            .create_host(&NewHost::launcher("dev-lab", "192.0.2.10"))
            .unwrap();
        let report = purge_profile_database_with(&paths, || credentials::OpenedStore {
            keyring: false,
            ..file_store(&dir)
        })
        .unwrap();
        assert!(!report.removed.is_empty());
        assert_eq!(report.secrets_deleted, 0);
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains("keyring"));
    }

    /// A failed migration leaves secrets in `credentials.json` behind the
    /// keyring: the purge clears them there too before claiming deletion.
    #[test]
    fn purge_after_a_failed_migration_clears_the_fallback_too() {
        use crate::credentials::{host_key, FilePasswordStore, PasswordStore};
        use crate::store::{LauncherStore, NewHost};
        let dir = tempfile::tempdir().unwrap();
        let paths = compat_profile(&dir);
        let id = LauncherStore::open(paths.launcher_db())
            .unwrap()
            .create_host(&NewHost::launcher("dev-lab", "192.0.2.10"))
            .unwrap()
            .id;
        let fallback = FilePasswordStore::new(paths.credentials_file());
        fallback.set(&host_key(id), "old-secret").unwrap();
        let report = purge_profile_database_with(&paths, || credentials::OpenedStore {
            migration_error: Some(anyhow::anyhow!("1 of 1 stored secrets could not move")),
            ..file_store(&dir)
        })
        .unwrap();
        assert_eq!(fallback.get(&host_key(id)).unwrap(), None);
        assert!(report.secrets_deleted > 0);
    }

    #[test]
    fn purge_without_a_database_never_opens_the_credential_store() {
        let dir = tempfile::tempdir().unwrap();
        let paths = compat_profile(&dir);
        let report =
            purge_profile_database_with(&paths, || panic!("nothing to delete: no store")).unwrap();
        assert!(report.removed.is_empty() && report.warnings.is_empty());
    }

    #[test]
    fn purge_does_not_hand_old_secrets_to_reused_ids() {
        use crate::credentials::{host_key, FilePasswordStore, PasswordStore};
        use crate::store::{LauncherStore, NewHost};
        let dir = tempfile::tempdir().unwrap();
        let roots = profile::RootDirs {
            data_root: dir.path().to_path_buf(),
            config_root: dir.path().to_path_buf(),
            compat: true,
        };
        let paths = profile::compat_paths(&roots, dir.path().join("ssh_config"));
        let secrets = FilePasswordStore::new(dir.path().join("secrets.json"));

        let old_id = {
            let store = LauncherStore::open(paths.launcher_db()).unwrap();
            let id = store
                .create_host(&NewHost::launcher("dev-lab", "192.0.2.10"))
                .unwrap()
                .id;
            secrets.set(&host_key(id), "old-secret").unwrap();
            id
        };
        let report = purge_profile_database_with(&paths, || file_store(&dir)).unwrap();
        assert!(!report.removed.is_empty());
        assert!(report.secrets_deleted > 0);

        let store = LauncherStore::open(paths.launcher_db()).unwrap();
        let new_id = store
            .create_host(&NewHost::launcher("team-prod", "198.51.100.20"))
            .unwrap()
            .id;
        assert_eq!(new_id, old_id, "a fresh database reuses the id");
        assert_eq!(secrets.get(&host_key(new_id)).unwrap(), None);
    }
}
