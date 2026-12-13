//! A `-F` path ssh can pass on to its jump helpers.
//!
//! ssh builds the implicit ProxyCommand of a `ProxyJump` as one string,
//! `ssh -F <path> ... -W [%h]:%p <hop>`, with the `-F` path copied in
//! unquoted, and runs it through `sh -c`. A selected config whose path has a
//! space (macOS `Application Support`) or a shell character therefore breaks
//! every jump host. Such a path is handed to ssh as a one-line wrapper config
//! (`Include "<path>"`) at a shell-safe path in a per-user, owner-only
//! runtime directory. The wrapper is kept: a detached tunnel's ssh may read it
//! after the command that started it has exited.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// `ssh_config` itself when a shell keeps it one word, else its wrapper.
/// Falls back to `ssh_config` when no wrapper can be made: ssh then reports
/// the unreadable config at the first jump instead of connecting elsewhere.
pub(crate) fn argv_config_path(ssh_config: &Path) -> Cow<'_, Path> {
    if shell_safe(ssh_config) {
        return Cow::Borrowed(ssh_config);
    }
    match runtime_dir().and_then(|dir| wrapper_in(&dir, ssh_config)) {
        Ok(wrapper) => Cow::Owned(wrapper),
        Err(_) => Cow::Borrowed(ssh_config),
    }
}

/// Only characters `sh` takes literally inside a word, and no `%` (ssh
/// expands those in a ProxyCommand) or leading `~`.
fn shell_safe(path: &Path) -> bool {
    path.to_str().is_some_and(|p| {
        !p.is_empty()
            && p.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(c, '/' | '.' | '_' | '-' | '+' | ',' | ':' | '@' | '=')
            })
    })
}

/// `<base>/sshub-<uid>`, created owner-only. `base` is `$XDG_RUNTIME_DIR`
/// (per-user already) or the system temp dir; in a shared one the directory
/// may have been made by someone else, so an existing one is used only when
/// it is a real directory we own that nobody else can write.
#[cfg(unix)]
fn runtime_dir() -> std::io::Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && shell_safe(p))
        .unwrap_or_else(std::env::temp_dir);
    owned_dir(&base)
}

#[cfg(not(unix))]
fn runtime_dir() -> std::io::Result<PathBuf> {
    Err(std::io::Error::other("no per-user runtime directory"))
}

#[cfg(unix)]
fn owned_dir(base: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let uid = unsafe { libc::getuid() };
    let dir = base.join(format!("sshub-{uid}"));
    if !shell_safe(&dir) {
        return Err(std::io::Error::other("runtime directory is not shell-safe"));
    }
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(std::io::Error::other(format!(
            "{} is not a private directory of this user",
            dir.display()
        )));
    }
    Ok(dir)
}

/// The wrapper for `ssh_config` in `dir`, written (atomically) unless an
/// identical one is there. One file per config path.
fn wrapper_in(dir: &Path, ssh_config: &Path) -> std::io::Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    let text = ssh_config
        .to_str()
        .filter(|p| !p.contains(['"', '\n', '\r']));
    let Some(text) = text else {
        // `Include` has no way to quote these.
        return Err(std::io::Error::other("config path cannot be included"));
    };
    let content = format!("Include \"{text}\"\n");
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    ssh_config.hash(&mut hasher);
    let path = dir.join(format!("ssh-config-{:016x}.conf", hasher.finish()));
    if std::fs::read_to_string(&path).is_ok_and(|c| c == content) {
        return Ok(path);
    }
    let mut tmp = tempfile::Builder::new()
        .prefix(".ssh-config-")
        .tempfile_in(dir)?;
    std::io::Write::write_all(&mut tmp, content.as_bytes())?;
    tmp.persist(&path).map_err(|e| e.error)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_safe_path_is_used_as_is() {
        let p = Path::new("/home/alice/.config/sshub/ssh_config");
        assert_eq!(argv_config_path(p), Cow::Borrowed(p));
        assert!(!shell_safe(Path::new(
            "/Users/alice/Library/Application Support/ssh_config"
        )));
        assert!(!shell_safe(Path::new("/x/$(id)/cfg")));
        assert!(!shell_safe(Path::new("/x/50%/cfg")));
    }

    #[cfg(unix)]
    #[test]
    fn a_runtime_dir_someone_else_can_write_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let dir = owned_dir(base.path()).unwrap();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(owned_dir(base.path()).is_err());
    }

    /// Asked of the real ssh: a destination two jumps deep behind a config
    /// whose path has a space. Through the wrapper every jump helper reads
    /// the config (and dials the hop it names: port 1 refuses); with the raw
    /// path the first helper cannot even open it.
    #[cfg(unix)]
    #[test]
    fn jumps_read_a_config_whose_path_has_a_space_via_real_ssh() {
        use std::process::Command;
        if Command::new("ssh").arg("-V").output().is_err() {
            crate::test_support::tool_missing("ssh");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let spaced = root.path().join("Application Support");
        std::fs::create_dir(&spaced).unwrap();
        let cfg = spaced.join("ssh_config");
        std::fs::write(
            &cfg,
            "Host dest-1\n    HostName 192.0.2.9\n    ProxyJump hop-2\n\
             Host hop-2\n    HostName 192.0.2.8\n    ProxyJump hop-1\n\
             Host hop-1\n    HostName 127.0.0.1\n    Port 1\n\
             Host *\n    BatchMode yes\n    ConnectTimeout 3\n    UserKnownHostsFile /dev/null\n",
        )
        .unwrap();
        let run = |config: &Path| {
            let out = Command::new("ssh")
                .arg("-F")
                .arg(config)
                .args(["dest-1", "true"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        let raw = run(&cfg);
        assert!(raw.contains("Can't open user config file"), "{raw}");

        let runtime = tempfile::tempdir().unwrap();
        let wrapper = wrapper_in(&owned_dir(runtime.path()).unwrap(), &cfg).unwrap();
        assert!(shell_safe(&wrapper) || !shell_safe(runtime.path()));
        let wrapped = run(&wrapper);
        assert!(
            !wrapped.contains("Can't open user config file"),
            "{wrapped}"
        );
        assert!(wrapped.contains("Connection refused"), "{wrapped}");
        // Written once, reused after.
        assert_eq!(
            wrapper_in(&owned_dir(runtime.path()).unwrap(), &cfg).unwrap(),
            wrapper
        );
    }
}
