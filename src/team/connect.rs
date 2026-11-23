//! Connecting to a shared (team) server: the one place that decides whether a
//! front end may send, and the one place that builds the ssh argv for it.
//!
//! Stage 1 spaces hold no passwords (`creds: none`), so no binding prompt is
//! ever produced and nothing here touches a password store, an askpass helper
//! or the personal keyring. What is left to decide is the first use of a
//! server whose host key nobody pinned.

use std::io::Write;

use base64::Engine;

use crate::app::util::prepare_cli_session_argv;
use crate::ssh::{build_ssh_argv, SshHost};
use crate::team::view::SharedHost;

/// The stored binding and the current endpoint, in full. Stage 2 (sealed
/// passwords) fills it; Stage 1 never produces it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingPrompt {
    pub stored: String,
    pub current: String,
}

/// "This server's key has not been verified by the team": one yes/no.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirstUsePrompt {
    /// `space/name`, the qualified name the member knows it by.
    pub host: String,
    pub fingerprint: Option<[u8; 32]>,
    pub added_by: String,
    pub first_seen: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Send,
    PromptBinding(BindingPrompt),
    PromptFirstUse(FirstUsePrompt),
}

/// What may happen on connect, assuming no first-use yes is remembered.
pub fn decide(h: &SharedHost) -> Decision {
    decide_remembered(h, false)
}

/// [`decide`] for a caller that keeps the member's first-use answers (a local
/// table on this device, never an op): `first_use_ok` is a remembered yes for
/// this host. A pin makes the question moot: ssh itself verifies the key.
pub fn decide_remembered(h: &SharedHost, first_use_ok: bool) -> Decision {
    if h.fields.pin.is_some() || first_use_ok {
        return Decision::Send;
    }
    Decision::PromptFirstUse(FirstUsePrompt {
        host: format!("{}/{}", h.space_name, h.name),
        fingerprint: None,
        added_by: h.added_by.clone(),
        first_seen: h.first_seen,
    })
}

/// A front end that cannot render a prompt (headless, exec, scripts, a TUI
/// screen without the modal) sends only on `Send`. A prompt decision never
/// authorizes a send by itself either: a front end that can prompt asks, then
/// calls [`decide_remembered`] again with the answer.
pub fn may_send(d: &Decision, _can_prompt: bool) -> bool {
    matches!(d, Decision::Send)
}

/// The ssh argv for `h`.
///
/// - `ForwardAgent=no` unless an approved effective `forward_agent` says yes.
/// - The startup command keeps the login shell (`prepare_cli_session_argv`,
///   #171) only when an approved effective `remote_command` exists.
/// - A pin becomes a temporary known_hosts file and strict checking. The file
///   has a random name, mode 0600 and holds only a public key; it is left in
///   the OS temp directory for the temp cleaner, because ssh reads it after
///   this function returns. If it cannot be written the argv trusts no key
///   at all, so the connect fails closed.
/// - No network share, no password, no askpass, no personal identity: the
///   jump chain is passed as plain text so no personal hop row is consulted.
pub fn argv(h: &SharedHost) -> Vec<String> {
    let f = &h.fields;
    let mut host = SshHost::new(h.name.clone());
    host.hostname = Some(f.address.clone());
    host.user = f.username.clone();
    host.port = f.port;
    host.forward_agent = Some(f.forward_agent == Some(true));
    host.remote_command = f.remote_command.clone();
    let has_command = f.remote_command.as_deref().is_some_and(|c| !c.is_empty());

    let mut argv = prepare_cli_session_argv(build_ssh_argv(&host), false, false);
    if let Some(jump) = &f.proxy_jump {
        // Before the target, which is followed by `-- <command>` when set.
        let target = argv.len() - if has_command { 3 } else { 1 };
        argv.splice(target..target, ["-J".to_string(), jump.clone()]);
    }
    if let Some(pin) = &f.pin {
        let file = pin_known_hosts(&f.address, f.port, pin).unwrap_or_else(|| "/dev/null".into());
        argv.splice(
            1..1,
            [
                "-o".to_string(),
                format!("UserKnownHostsFile={file}"),
                "-o".into(),
                "StrictHostKeyChecking=yes".into(),
                "-o".into(),
                "HostKeyAlgorithms=ssh-ed25519".into(),
            ],
        );
    }
    argv
}

/// The ssh wire blob of a pinned ed25519 key (the pin is the raw 32 byte
/// public key `capture_pin` scanned).
fn ssh_blob(pin: &[u8; 32]) -> Vec<u8> {
    let mut blob = Vec::with_capacity(51);
    for part in [&b"ssh-ed25519"[..], &pin[..]] {
        blob.extend_from_slice(&(part.len() as u32).to_be_bytes());
        blob.extend_from_slice(part);
    }
    blob
}

/// What a person compares: `SHA256:` and the unpadded base64 of the SHA-256
/// of the ssh blob, as `ssh-keygen -l` prints it. Computed on display only.
pub fn fingerprint(pin: &[u8; 32]) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "SHA256:{}",
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(ssh_blob(pin)))
    )
}

/// The known_hosts line of a pinned ed25519 key.
pub fn known_hosts_line(address: &str, port: Option<u16>, pin: &[u8; 32]) -> String {
    let blob = ssh_blob(pin);
    let token = match port {
        Some(p) if p != 22 => format!("[{address}]:{p}"),
        _ => address.to_string(),
    };
    let key = base64::engine::general_purpose::STANDARD.encode(blob);
    format!("{token} ssh-ed25519 {key}\n")
}

/// Write the line to a new 0600 file (`tempfile` creates it exclusively with
/// a random name, so a planted file in a shared temp directory is never used).
fn pin_known_hosts(address: &str, port: Option<u16>, pin: &[u8; 32]) -> Option<String> {
    let mut file = tempfile::Builder::new()
        .prefix("sshub-team-kh-")
        .tempfile()
        .ok()?;
    file.write_all(known_hosts_line(address, port, pin).as_bytes())
        .ok()?;
    let (_, path) = file.keep().ok()?;
    Some(path.to_string_lossy().into_owned())
}
