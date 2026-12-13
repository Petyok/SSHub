use std::collections::{HashMap, HashSet};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::config::{tunnel_backoff_delay, tunnel_failure_attempt, TunnelReconnectConfig};
use crate::session::hop_auth::HopSecret;
use crate::session::PendingSecret;
use crate::store::{ManagedHost, ResolvedConnection, Tunnel};

pub mod audit;
pub mod spawn;

pub use audit::log_tunnel_reconnect_events;
pub use spawn::{
    build_tunnel_argv, ensure_tunnel_pid_dir, is_local_port_bound, is_pid_alive, kill_pid,
    read_tunnel_pid, remove_tunnel_pid, spawn_detached_tunnel, splice_tunnel_ssh_options,
    stage_tunnel_askpass, stop_detached_tunnel, tunnel_pid_path, tunnel_runtime_state,
    write_tunnel_pid, TunnelRuntimeState,
};

/// The tunnel host `host_id` and its effective connection. A failed
/// resolution is an error, never the stored row: that row may lack an
/// inherited jump, and the tunnel would then go direct.
pub fn resolve_tunnel_host(
    store: &crate::store::LauncherStore,
    host_id: i64,
) -> Result<(ManagedHost, ResolvedConnection)> {
    let host = store
        .get_host(host_id)?
        .ok_or_else(|| anyhow::anyhow!("No host associated with tunnel"))?;
    let resolved = store.resolve_connection(&host)?;
    Ok((host, resolved))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconnectEvent {
    Attempt {
        tunnel_id: i64,
        attempt: u32,
    },
    Reconnected {
        tunnel_id: i64,
    },
    GaveUp {
        tunnel_id: i64,
        attempts: u32,
        error: String,
    },
}

impl ReconnectEvent {
    pub fn tunnel_id(&self) -> i64 {
        match self {
            Self::Attempt { tunnel_id, .. }
            | Self::Reconnected { tunnel_id }
            | Self::GaveUp { tunnel_id, .. } => *tunnel_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReconnectPhase {
    Reconnecting,
    GaveUp,
}

#[derive(Debug, Clone)]
struct ReconnectState {
    attempt: u32,
    next_retry: Instant,
    phase: ReconnectPhase,
    last_error: String,
}

#[derive(Debug)]
pub enum TunnelStatus {
    Up,
    Down,
    Error(String),
}

impl TunnelStatus {
    pub fn label(&self) -> &str {
        match self {
            TunnelStatus::Up => "up",
            TunnelStatus::Down => "down",
            TunnelStatus::Error(_) => "error",
        }
    }
}

/// Cap on the stderr kept per tunnel process (bytes); past it the oldest
/// output is dropped down to [`STDERR_TAIL_KEEP`].
const STDERR_TAIL_CAP: usize = 8192;
const STDERR_TAIL_KEEP: usize = 4096;

/// Append one stderr line to `buf`, trimming old output from the front once
/// `buf` passes [`STDERR_TAIL_CAP`].
fn push_stderr_line(buf: &mut String, line: &str) {
    buf.push_str(line);
    buf.push('\n');
    if buf.len() > STDERR_TAIL_CAP {
        // `cut` is a byte offset: step back to a char boundary so a multibyte
        // character is never split.
        let mut cut = buf.len() - STDERR_TAIL_KEEP;
        while !buf.is_char_boundary(cut) {
            cut -= 1;
        }
        buf.drain(..cut);
    }
}

/// Lines of a child's stderr until EOF, split as raw bytes and decoded
/// lossily, so a non-UTF-8 line cannot end the read early and leave ssh
/// writing into a closed pipe (issue #177). A trailing `\r` is stripped.
pub(crate) fn lossy_lines(r: impl std::io::BufRead) -> impl Iterator<Item = String> {
    r.split(b'\n').map_while(Result::ok).map(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(&line);
        String::from_utf8_lossy(line).into_owned()
    })
}

/// Feed every stderr line from `r` into `buf` until EOF.
fn read_stderr_lines(r: impl std::io::BufRead, buf: &Mutex<String>) {
    for line in lossy_lines(r) {
        if let Ok(mut s) = buf.lock() {
            push_stderr_line(&mut s, &line);
        }
    }
}

struct TunnelProcess {
    child: Child,
    /// The definition the child was started with.
    tunnel: Tunnel,
    started_at: Instant,
    status: TunnelStatus,
    /// True until the child survives [`TunnelReconnectConfig::stable_secs`].
    proving: bool,
    stderr_tail: Arc<Mutex<String>>,
    _askpass: Option<crate::session::askpass::AskpassSecret>,
}

pub struct TunnelManager {
    processes: HashMap<i64, TunnelProcess>,
    reconnect: HashMap<i64, ReconnectState>,
    user_stopped: HashSet<i64>,
    /// Last error for tunnels without keep-alive (no live process entry).
    terminal_errors: HashMap<i64, String>,
    /// The profile's selected ssh config, where a jump hop's name resolves.
    ssh_config: std::path::PathBuf,
}

impl Default for TunnelManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TunnelManager {
    pub fn new() -> Self {
        Self {
            processes: HashMap::new(),
            reconnect: HashMap::new(),
            user_stopped: HashSet::new(),
            terminal_errors: HashMap::new(),
            ssh_config: crate::ssh::expand_tilde("~/.ssh/config"),
        }
    }

    /// Tunnels started from now on read `ssh_config` (the profile's selected
    /// one) instead of ssh's default.
    pub fn set_ssh_config(&mut self, ssh_config: std::path::PathBuf) {
        self.ssh_config = ssh_config;
    }

    pub fn start(
        &mut self,
        tunnel: &Tunnel,
        host: &ManagedHost,
        resolved: &ResolvedConnection,
        secret: Option<&PendingSecret>,
        hops: &[HopSecret],
    ) -> Result<()> {
        if self.processes.contains_key(&tunnel.id) {
            self.stop_process(tunnel.id)?;
        }

        let mut args = build_tunnel_argv(
            tunnel,
            host,
            resolved,
            secret.is_some() || !hops.is_empty(),
            &self.ssh_config,
        )?;
        let staged = stage_tunnel_askpass(&mut args, secret, hops)?;

        let mut cmd = Command::new(&args[0]);
        cmd.args(&args[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        let askpass = staged.map(|(guard, env)| {
            cmd.envs(env);
            guard
        });

        let mut child = cmd.spawn()?;

        let stderr_tail = Arc::new(Mutex::new(String::new()));
        if let Some(err) = child.stderr.take() {
            let buf = Arc::clone(&stderr_tail);
            let _ = std::thread::Builder::new()
                .name("sshub-tunnel-stderr".into())
                .spawn(move || read_stderr_lines(std::io::BufReader::new(err), &buf));
        }

        self.processes.insert(
            tunnel.id,
            TunnelProcess {
                child,
                tunnel: tunnel.clone(),
                started_at: Instant::now(),
                status: TunnelStatus::Up,
                proving: true,
                stderr_tail,
                _askpass: askpass,
            },
        );
        self.terminal_errors.remove(&tunnel.id);

        Ok(())
    }

    /// User-initiated stop: kill the child and suppress auto-reconnect.
    pub fn stop_user(&mut self, tunnel_id: i64) -> Result<()> {
        self.user_stopped.insert(tunnel_id);
        self.reconnect.remove(&tunnel_id);
        self.terminal_errors.remove(&tunnel_id);
        self.stop_process(tunnel_id)
    }

    fn stop_process(&mut self, tunnel_id: i64) -> Result<()> {
        if let Some(mut proc) = self.processes.remove(&tunnel_id) {
            let _ = proc.child.kill();
            let _ = proc.child.wait();
        }
        Ok(())
    }

    pub fn mark_user_stopped(&mut self, tunnel_id: i64) {
        self.user_stopped.insert(tunnel_id);
        self.reconnect.remove(&tunnel_id);
    }

    pub fn resume_auto_reconnect(&mut self, tunnel_id: i64) {
        self.user_stopped.remove(&tunnel_id);
        self.reconnect.remove(&tunnel_id);
        self.terminal_errors.remove(&tunnel_id);
    }

    pub fn clear_user_stopped(&mut self, tunnel_id: i64) {
        self.user_stopped.remove(&tunnel_id);
    }

    pub fn is_reconnecting(&self, tunnel_id: i64) -> bool {
        self.reconnect
            .get(&tunnel_id)
            .is_some_and(|r| r.phase == ReconnectPhase::Reconnecting)
    }

    pub fn is_gave_up(&self, tunnel_id: i64) -> bool {
        self.reconnect
            .get(&tunnel_id)
            .is_some_and(|r| r.phase == ReconnectPhase::GaveUp)
    }

    pub fn needs_tunnel_list(&self) -> bool {
        !self.processes.is_empty() || !self.reconnect.is_empty()
    }

    /// Owned children and scheduled retries must finish before replacing their profile.
    pub fn has_active_work(&self) -> bool {
        !self.processes.is_empty()
            || self
                .reconnect
                .values()
                .any(|state| state.phase == ReconnectPhase::Reconnecting)
    }

    pub fn check_health(
        &mut self,
        tunnels: &[Tunnel],
        cfg: &TunnelReconnectConfig,
    ) -> Vec<ReconnectEvent> {
        let mut events = Vec::new();
        let stable = Duration::from_secs(cfg.stable_secs.max(1));
        let mut exited: Vec<(i64, String, Duration)> = Vec::new();
        let mut stabilized: Vec<i64> = Vec::new();

        for (&id, proc) in self.processes.iter_mut() {
            if !matches!(proc.status, TunnelStatus::Up) {
                continue;
            }
            if proc.proving && proc.started_at.elapsed() >= stable {
                proc.proving = false;
                stabilized.push(id);
            }
            match proc.child.try_wait() {
                Ok(Some(status)) => {
                    let detail = proc
                        .stderr_tail
                        .lock()
                        .ok()
                        .and_then(|s| s.lines().last().map(|l| l.trim().to_string()))
                        .unwrap_or_default();
                    let err = if status.success() {
                        "tunnel exited".into()
                    } else if detail.is_empty() {
                        format!("exited with {status}")
                    } else {
                        detail
                    };
                    exited.push((id, err, proc.started_at.elapsed()));
                }
                Ok(None) => {}
                Err(e) => {
                    exited.push((id, format!("{e}"), proc.started_at.elapsed()));
                }
            }
        }

        for id in stabilized {
            if self.reconnect.remove(&id).is_some() {
                events.push(ReconnectEvent::Reconnected { tunnel_id: id });
            }
        }

        for (id, err, uptime) in exited {
            let _ = self.processes.remove(&id);
            let auto = tunnels
                .iter()
                .find(|t| t.id == id)
                .is_some_and(|t| t.auto_connect);
            if auto && !self.user_stopped.contains(&id) {
                events.extend(self.record_tunnel_failure(id, &err, cfg, uptime));
            } else if !auto {
                self.terminal_errors.insert(id, err);
            }
        }
        events
    }

    fn record_tunnel_failure(
        &mut self,
        tunnel_id: i64,
        err: &str,
        cfg: &TunnelReconnectConfig,
        uptime: Duration,
    ) -> Vec<ReconnectEvent> {
        if self.user_stopped.contains(&tunnel_id) {
            return Vec::new();
        }
        let current = self
            .reconnect
            .get(&tunnel_id)
            .map(|r| r.attempt)
            .unwrap_or(0);
        let next = tunnel_failure_attempt(current, uptime.as_secs(), cfg.stable_secs.max(1));
        if cfg.max_attempts > 0 && next >= cfg.max_attempts {
            self.reconnect.insert(
                tunnel_id,
                ReconnectState {
                    attempt: next,
                    next_retry: Instant::now(),
                    phase: ReconnectPhase::GaveUp,
                    last_error: err.to_string(),
                },
            );
            return vec![ReconnectEvent::GaveUp {
                tunnel_id,
                attempts: next,
                error: err.to_string(),
            }];
        }
        self.schedule_reconnect(tunnel_id, err, cfg, next);
        Vec::new()
    }

    /// Schedule reconnect after a keep-alive tunnel failed to spawn at bootstrap.
    /// Returns a gave-up event when the retry budget is exhausted.
    pub fn on_auto_start_failed(
        &mut self,
        tunnel_id: i64,
        err: &str,
        cfg: &TunnelReconnectConfig,
    ) -> Option<ReconnectEvent> {
        if self.user_stopped.contains(&tunnel_id) {
            return None;
        }
        let current = self
            .reconnect
            .get(&tunnel_id)
            .map(|r| r.attempt)
            .unwrap_or(0);
        let next = if self.reconnect.contains_key(&tunnel_id) {
            tunnel_failure_attempt(current, 0, cfg.stable_secs.max(1))
        } else {
            0
        };
        if cfg.max_attempts > 0 && next >= cfg.max_attempts {
            self.reconnect.insert(
                tunnel_id,
                ReconnectState {
                    attempt: next,
                    next_retry: Instant::now(),
                    phase: ReconnectPhase::GaveUp,
                    last_error: err.to_string(),
                },
            );
            return Some(ReconnectEvent::GaveUp {
                tunnel_id,
                attempts: next,
                error: err.to_string(),
            });
        }
        self.schedule_reconnect(tunnel_id, err, cfg, next);
        None
    }

    fn schedule_reconnect(
        &mut self,
        tunnel_id: i64,
        err: &str,
        cfg: &TunnelReconnectConfig,
        attempt: u32,
    ) {
        let delay = tunnel_backoff_delay(attempt.max(1), tunnel_id, cfg);
        self.reconnect.insert(
            tunnel_id,
            ReconnectState {
                attempt,
                next_retry: Instant::now() + delay,
                phase: ReconnectPhase::Reconnecting,
                last_error: err.to_string(),
            },
        );
    }

    pub fn tick_reconnect(
        &mut self,
        tunnels: &[Tunnel],
        cfg: &TunnelReconnectConfig,
        resolve_host: impl Fn(i64) -> Result<(ManagedHost, ResolvedConnection)>,
        resolve_secret: impl Fn(
            &ManagedHost,
            &ResolvedConnection,
        ) -> (Option<PendingSecret>, Vec<HopSecret>),
    ) -> Vec<ReconnectEvent> {
        let now = Instant::now();
        let live_ids: std::collections::HashSet<i64> = tunnels.iter().map(|t| t.id).collect();
        self.reconnect.retain(|id, _| live_ids.contains(id));
        self.terminal_errors.retain(|id, _| live_ids.contains(id));

        let due: Vec<i64> = self
            .reconnect
            .iter()
            .filter(|(_, r)| r.phase == ReconnectPhase::Reconnecting && now >= r.next_retry)
            .map(|(&id, _)| id)
            .collect();

        let mut events = Vec::new();
        for tunnel_id in due {
            if self.processes.contains_key(&tunnel_id) {
                continue;
            }
            let Some(tunnel) = tunnels.iter().find(|t| t.id == tunnel_id) else {
                self.reconnect.remove(&tunnel_id);
                continue;
            };
            if !tunnel.auto_connect || self.user_stopped.contains(&tunnel_id) {
                self.reconnect.remove(&tunnel_id);
                continue;
            }

            let stored = self
                .reconnect
                .get(&tunnel_id)
                .map(|r| r.attempt)
                .unwrap_or(0);
            let attempt = stored.saturating_add(1);
            let next_on_fail = tunnel_failure_attempt(stored, 0, cfg.stable_secs.max(1));
            let is_final_try = cfg.max_attempts > 0 && next_on_fail >= cfg.max_attempts;

            if !is_final_try {
                events.push(ReconnectEvent::Attempt { tunnel_id, attempt });
            }

            let hosted = match tunnel.host_id {
                Some(id) => resolve_host(id),
                None => Err(anyhow::anyhow!("No host associated with tunnel")),
            };
            let (host, resolved) = match hosted {
                Ok(hosted) => hosted,
                Err(e) => {
                    let err = format!("{e:#}");
                    events.extend(self.record_tunnel_failure(tunnel_id, &err, cfg, Duration::ZERO));
                    continue;
                }
            };
            let (secret, hops) = resolve_secret(&host, &resolved);
            match self.start(tunnel, &host, &resolved, secret.as_ref(), &hops) {
                Ok(()) => {}
                Err(e) => {
                    let err = format!("{e:#}");
                    events.extend(self.record_tunnel_failure(tunnel_id, &err, cfg, Duration::ZERO));
                }
            }
        }
        events
    }

    pub fn status(&self, tunnel_id: i64) -> &str {
        if let Some(proc) = self.processes.get(&tunnel_id) {
            if matches!(proc.status, TunnelStatus::Up) {
                if proc.proving {
                    if self.is_reconnecting(tunnel_id) {
                        return "reconnecting";
                    }
                    return "starting";
                }
                return "up";
            }
            return proc.status.label();
        }
        match self.reconnect.get(&tunnel_id).map(|r| r.phase) {
            Some(ReconnectPhase::Reconnecting) => return "reconnecting",
            Some(ReconnectPhase::GaveUp) => return "gave_up",
            None => {}
        }
        if self.terminal_errors.contains_key(&tunnel_id) {
            return "error";
        }
        if self.processes.contains_key(&tunnel_id) {
            return self.processes.get(&tunnel_id).unwrap().status.label();
        }
        "stopped"
    }

    pub fn error_detail(&self, tunnel_id: i64) -> Option<&str> {
        if let Some(TunnelStatus::Error(msg)) = self.processes.get(&tunnel_id).map(|p| &p.status) {
            return Some(msg.as_str());
        }
        if let Some(err) = self.terminal_errors.get(&tunnel_id) {
            return Some(err.as_str());
        }
        self.reconnect
            .get(&tunnel_id)
            .map(|r| r.last_error.as_str())
    }

    pub fn reconnect_attempt(&self, tunnel_id: i64) -> Option<u32> {
        self.reconnect.get(&tunnel_id).map(|r| r.attempt)
    }

    pub fn reconnect_countdown_secs(&self, tunnel_id: i64) -> Option<u64> {
        let r = self.reconnect.get(&tunnel_id)?;
        if r.phase != ReconnectPhase::Reconnecting {
            return None;
        }
        Some(
            r.next_retry
                .saturating_duration_since(Instant::now())
                .as_secs(),
        )
    }

    pub fn has_child(&self, tunnel_id: i64) -> bool {
        self.processes.contains_key(&tunnel_id)
    }

    /// Whether our child for `tunnel` forwards something other than `tunnel`
    /// now says (host, type, ports, remote host): an edit made elsewhere. A
    /// label or keep-alive change needs no new child.
    pub fn forwards_stale(&self, tunnel: &Tunnel) -> bool {
        let forward = |t: &Tunnel| {
            (
                t.host_id,
                t.tunnel_type,
                t.local_port,
                t.remote_host.clone(),
                t.remote_port,
            )
        };
        self.processes
            .get(&tunnel.id)
            .is_some_and(|p| forward(&p.tunnel) != forward(tunnel))
    }

    pub fn is_running(&self, tunnel_id: i64) -> bool {
        self.processes
            .get(&tunnel_id)
            .is_some_and(|p| matches!(p.status, TunnelStatus::Up) && !p.proving)
    }

    pub fn active_count(&self) -> usize {
        self.processes
            .values()
            .filter(|p| matches!(p.status, TunnelStatus::Up) && !p.proving)
            .count()
    }

    pub fn uptime_secs(&self, tunnel_id: i64) -> Option<u64> {
        self.processes
            .get(&tunnel_id)
            .filter(|p| matches!(p.status, TunnelStatus::Up) && !p.proving)
            .map(|p| p.started_at.elapsed().as_secs())
    }
}

impl Drop for TunnelManager {
    fn drop(&mut self) {
        for (_, mut proc) in self.processes.drain() {
            let _ = proc.child.kill();
            let _ = proc.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn stderr_tail_trim_does_not_split_a_multibyte_char() {
        let mut buf = String::new();
        // Two-byte chars after a one-byte prefix, so the trim point lands
        // inside a char whenever the buffer crosses the cap on an odd length.
        for i in 0..200 {
            push_stderr_line(&mut buf, &format!("x{}", "\u{e9}".repeat(50 + i % 7)));
        }
        assert!(buf.len() <= STDERR_TAIL_CAP);
        assert!(buf.ends_with('\n'));
    }

    #[test]
    fn stderr_reader_survives_a_non_utf8_line() {
        let buf = Mutex::new(String::new());
        read_stderr_lines(&b"first\r\n\xff\xfe bad\nlast one\n"[..], &buf);
        assert_eq!(
            *buf.lock().unwrap(),
            "first\n\u{fffd}\u{fffd} bad\nlast one\n"
        );
    }

    #[test]
    fn active_work_excludes_exhausted_reconnects() {
        let mut mgr = TunnelManager::new();
        let cfg = TunnelReconnectConfig {
            max_attempts: 2,
            ..Default::default()
        };
        assert!(!mgr.has_active_work());
        mgr.on_auto_start_failed(1, "offline", &cfg);
        assert!(mgr.has_active_work());
        mgr.on_auto_start_failed(1, "offline", &cfg);
        mgr.on_auto_start_failed(1, "offline", &cfg);
        assert!(mgr.is_gave_up(1));
        assert!(!mgr.has_active_work());
        assert!(mgr.needs_tunnel_list());
        mgr.on_auto_start_failed(2, "offline", &cfg);
        assert!(mgr.has_active_work());
        mgr.mark_user_stopped(2);
        assert!(!mgr.has_active_work());
    }

    #[test]
    fn owned_child_blocks_even_with_exhausted_reconnect() {
        let mut mgr = TunnelManager::new();
        let cfg = TunnelReconnectConfig {
            max_attempts: 1,
            ..Default::default()
        };
        mgr.on_auto_start_failed(1, "offline", &cfg);
        mgr.on_auto_start_failed(1, "offline", &cfg);
        assert!(mgr.is_gave_up(1));
        let child = Command::new("sh")
            .args(["-c", "read value"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        mgr.processes.insert(
            1,
            TunnelProcess {
                child,
                tunnel: Tunnel {
                    id: 1,
                    host_id: None,
                    tunnel_type: crate::store::TunnelType::Local,
                    local_port: 18089,
                    remote_host: "localhost".into(),
                    remote_port: 80,
                    label: None,
                    auto_connect: true,
                    created_at: 0,
                    updated_at: 0,
                },
                started_at: Instant::now(),
                status: TunnelStatus::Up,
                proving: true,
                stderr_tail: Arc::new(Mutex::new(String::new())),
                _askpass: None,
            },
        );
        assert!(mgr.has_active_work());
        assert!(!mgr.is_running(1));
        mgr.processes.get_mut(&1).unwrap().proving = false;
        assert!(mgr.has_active_work());
        assert!(mgr.is_running(1));
        mgr.stop_user(1).unwrap();
        assert!(!mgr.has_active_work());
    }

    #[test]
    fn mark_user_stopped_clears_reconnect_state() {
        let mut mgr = TunnelManager::new();
        mgr.schedule_reconnect(1, "gone", &TunnelReconnectConfig::default(), 0);
        assert!(mgr.is_reconnecting(1));
        mgr.mark_user_stopped(1);
        assert!(!mgr.is_reconnecting(1));
    }

    #[test]
    fn resume_clears_user_stopped_and_gave_up() {
        let mut mgr = TunnelManager::new();
        mgr.mark_user_stopped(1);
        mgr.reconnect.insert(
            1,
            ReconnectState {
                attempt: 3,
                next_retry: Instant::now(),
                phase: ReconnectPhase::GaveUp,
                last_error: "fail".into(),
            },
        );
        mgr.resume_auto_reconnect(1);
        assert!(!mgr.user_stopped.contains(&1));
        assert!(!mgr.is_gave_up(1));
    }

    #[test]
    fn on_auto_start_failed_gives_up_at_max_attempts() {
        let mut mgr = TunnelManager::new();
        let cfg = TunnelReconnectConfig {
            max_attempts: 2,
            ..Default::default()
        };
        mgr.schedule_reconnect(1, "err1", &cfg, 1);
        let ev = mgr.on_auto_start_failed(1, "err2", &cfg);
        assert!(matches!(
            ev,
            Some(ReconnectEvent::GaveUp {
                tunnel_id: 1,
                attempts: 2,
                ..
            })
        ));
        assert!(mgr.is_gave_up(1));
    }

    #[test]
    fn status_reports_reconnecting_and_gave_up() {
        let mut mgr = TunnelManager::new();
        mgr.reconnect.insert(
            2,
            ReconnectState {
                attempt: 1,
                next_retry: Instant::now() + Duration::from_secs(5),
                phase: ReconnectPhase::Reconnecting,
                last_error: "wait".into(),
            },
        );
        assert_eq!(mgr.status(2), "reconnecting");
        let secs = mgr.reconnect_countdown_secs(2).unwrap();
        assert!((4..=5).contains(&secs));

        mgr.reconnect.insert(
            2,
            ReconnectState {
                attempt: 12,
                next_retry: Instant::now(),
                phase: ReconnectPhase::GaveUp,
                last_error: "done".into(),
            },
        );
        assert_eq!(mgr.status(2), "gave_up");
        assert_eq!(mgr.error_detail(2), Some("done"));
    }
}
