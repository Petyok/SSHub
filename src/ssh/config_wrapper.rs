//! A `-F` path ssh can pass on to its jump helpers.
//!
//! ssh builds the implicit ProxyCommand of a `ProxyJump` as one string,
//! `ssh -F <path> ... -W [%h]:%p <hop>`, with the `-F` path copied in
//! unquoted, and runs it through `sh -c`. A selected config whose path has a
//! space (macOS `Application Support`) or a shell character therefore breaks
//! every jump host. Such a config is handed to ssh as a symlink to it at a
//! shell-safe path in a per-user, owner-only runtime directory. ssh opens the
//! link the way it opens the config itself: a missing file is still `Can't
//! open user config file`, nothing in the path is expanded, and no extra
//! permission check applies (an `Include` would do all three differently).
//! The link is kept: a detached tunnel's ssh may read it after the command
//! that started it has exited.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// `ssh_config` itself when a shell keeps it one word, else a link to it.
/// When no link can be made, a path ssh refuses to open: every ssh of the
/// profile then fails saying so, instead of a jump helper's shell splitting
/// (or running) the raw path.
pub(crate) fn argv_config_path(ssh_config: &Path) -> Cow<'_, Path> {
    linked_config_path(ssh_config).unwrap_or(Cow::Borrowed(Path::new(NO_LINK)))
}

/// [`argv_config_path`], or why no link could be made: for a caller that
/// would never see ssh fail on the stand-in path.
pub(crate) fn linked_config_path(ssh_config: &Path) -> std::io::Result<Cow<'_, Path>> {
    if shell_safe(ssh_config) {
        return Ok(Cow::Borrowed(ssh_config));
    }
    link_to(ssh_config).map(Cow::Owned)
}

/// ssh reports `Can't open user config file <this>`.
const NO_LINK: &str = "/sshub-could-not-link-the-ssh-config-into-a-private-directory";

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

/// The link for `ssh_config` in the runtime directory: `$XDG_RUNTIME_DIR`
/// (per-user already) or the system temp dir.
#[cfg(unix)]
fn link_to(ssh_config: &Path) -> std::io::Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && shell_safe(p))
        .unwrap_or_else(std::env::temp_dir);
    link_in(&private_dir(&base)?, ssh_config)
}

#[cfg(not(unix))]
fn link_to(_: &Path) -> std::io::Result<PathBuf> {
    Err(std::io::Error::other("no per-user runtime directory"))
}

/// [`owned_dir`] in `base`; when someone else holds that name (anyone can
/// pre-create it in a shared temp dir), a fresh private directory in `base`,
/// made once per process and kept like the links in it. It is checked again
/// on every use: a temp cleaner may remove it, and someone else may then take
/// its name.
#[cfg(unix)]
fn private_dir(base: &Path) -> std::io::Result<PathBuf> {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Mutex, PoisonError};
    static FRESH: Mutex<BTreeMap<PathBuf, PathBuf>> = Mutex::new(BTreeMap::new());
    if let Ok(dir) = owned_dir(base) {
        return Ok(dir);
    }
    let mut fresh = FRESH.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(dir) = fresh.get(base) {
        if check_private(dir).is_ok() {
            return Ok(dir.clone());
        }
        fresh.remove(base);
    }
    let uid = unsafe { libc::getuid() };
    // Created owner-only under a random name nobody can have taken.
    let dir = tempfile::Builder::new()
        .prefix(&format!("sshub-{uid}-"))
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(base)?;
    if !shell_safe(dir.path()) {
        return Err(std::io::Error::other("runtime directory is not shell-safe"));
    }
    let dir = dir.keep();
    fresh.insert(base.to_path_buf(), dir.clone());
    Ok(dir)
}

/// `<base>/sshub-<uid>`, created owner-only. In a shared base the directory
/// may have been made by someone else, so an existing one is used only when
/// it is a real directory we own that nobody else can write.
#[cfg(unix)]
fn owned_dir(base: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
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
    check_private(&dir)?;
    Ok(dir)
}

/// `dir` is a real directory (not a link) of this user that nobody else can
/// write.
#[cfg(unix)]
fn check_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::getuid() } || meta.mode() & 0o077 != 0 {
        return Err(std::io::Error::other(format!(
            "{} is not a private directory of this user",
            dir.display()
        )));
    }
    Ok(())
}

/// The link to `ssh_config` (made absolute: a link resolves relative targets
/// from its own directory) in `dir`, replaced atomically unless it already
/// points there. One link per config path.
#[cfg(unix)]
fn link_in(dir: &Path, ssh_config: &Path) -> std::io::Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    let target = std::path::absolute(ssh_config)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    target.hash(&mut hasher);
    let path = dir.join(format!("ssh-config-{:016x}.conf", hasher.finish()));
    if std::fs::read_link(&path).is_ok_and(|t| t == target) {
        return Ok(path);
    }
    tempfile::Builder::new()
        .prefix(".ssh-config-")
        .make_in(dir, |tmp| std::os::unix::fs::symlink(&target, tmp))?
        .into_temp_path()
        .persist(&path)
        .map_err(|e| e.error)?;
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
    fn a_runtime_dir_someone_else_can_write_is_replaced_by_a_fresh_private_one() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let taken = owned_dir(base.path()).unwrap();
        assert_eq!(
            std::fs::metadata(&taken).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::set_permissions(&taken, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(owned_dir(base.path()).is_err());

        let dir = private_dir(base.path()).unwrap();
        assert_ne!(dir, taken);
        assert!(dir.starts_with(base.path()) && shell_safe(&dir), "{dir:?}");
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // One per process, not one per argv.
        assert_eq!(private_dir(base.path()).unwrap(), dir);
    }

    /// The fresh directory is remembered, but trusted only while it still is
    /// one: removed by a temp cleaner, swapped for a link or opened up, it is
    /// replaced instead of reused.
    #[cfg(unix)]
    #[test]
    fn a_remembered_runtime_dir_that_changed_is_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let taken = owned_dir(base.path()).unwrap();
        std::fs::set_permissions(&taken, std::fs::Permissions::from_mode(0o777)).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();

        let removed = private_dir(base.path()).unwrap();
        std::fs::remove_dir(&removed).unwrap();
        let linked = private_dir(base.path()).unwrap();
        assert_ne!(linked, removed);
        std::fs::remove_dir(&linked).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &linked).unwrap();
        let opened = private_dir(base.path()).unwrap();
        assert_ne!(opened, linked);
        std::fs::set_permissions(&opened, std::fs::Permissions::from_mode(0o777)).unwrap();
        let fresh = private_dir(base.path()).unwrap();
        assert_ne!(fresh, opened);
        assert!(check_private(&fresh).is_ok());
    }

    /// A base whose fresh directory would not be shell-safe gets none: no
    /// directory is left behind for the link that could not be made.
    #[cfg(unix)]
    #[test]
    fn a_runtime_base_that_is_not_shell_safe_is_left_empty() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("run d");
        std::fs::create_dir(&base).unwrap();
        for _ in 0..2 {
            assert!(private_dir(&base).is_err());
        }
        assert_eq!(std::fs::read_dir(&base).unwrap().count(), 0);
    }

    /// What the real ssh reads through the `-F` the argv gets for `config`,
    /// from a directory other than ours.
    #[cfg(unix)]
    fn ssh_g(config: &Path) -> (bool, String) {
        let argv = crate::ssh::with_ssh_config(vec!["ssh".into(), "dest-1".into()], config);
        assert_eq!(argv[1], "-F", "{argv:?}");
        assert!(shell_safe(Path::new(&argv[2])), "{argv:?}");
        let out = std::process::Command::new("ssh")
            .args(&argv[1..3])
            .args(["-G", "dest-1"])
            .current_dir("/")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }

    /// Asked of the real ssh: each config path the jump helper's shell would
    /// mangle reads exactly as `-F <path>` would, through the argv
    /// [`crate::ssh::with_ssh_config`] builds.
    #[cfg(unix)]
    #[test]
    fn an_awkward_config_path_reads_like_the_config_itself_via_real_ssh() {
        use std::os::unix::fs::PermissionsExt;
        if std::process::Command::new("ssh")
            .arg("-V")
            .output()
            .is_err()
        {
            crate::test_support::tool_missing("ssh");
            return;
        }
        // The links go to the process-wide runtime dir: the child gets one of
        // its own, which no other test can move and which goes with the test.
        let runtime = tempfile::tempdir().unwrap();
        if !crate::ssh::test_in_child(
            "ssh::config_wrapper::tests::an_awkward_config_path_reads_like_the_config_itself_via_real_ssh",
            &[("XDG_RUNTIME_DIR", Some(runtime.path().as_os_str()))],
        ) {
            let ours = runtime
                .path()
                .join(format!("sshub-{}", unsafe { libc::getuid() }));
            assert!(std::fs::read_dir(&ours).unwrap().count() > 0, "{ours:?}");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let write = |dir: &str, mode: u32| {
            let dir = root.path().join(dir);
            std::fs::create_dir(&dir).unwrap();
            let cfg = dir.join("ssh_config");
            std::fs::write(
                &cfg,
                "Host dest-1\n    HostName 192.0.2.9\n    User alice\n",
            )
            .unwrap();
            std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(mode)).unwrap();
            cfg
        };
        // A relative path names the file from our working directory.
        let spaced = write("rel d", 0o644);
        let cwd = std::env::current_dir().unwrap();
        let relative: PathBuf = cwd
            .components()
            .skip(1)
            .map(|_| Path::new(".."))
            .collect::<PathBuf>()
            .join(spaced.strip_prefix("/").unwrap());
        assert!(relative.is_relative());
        for cfg in [
            spaced.clone(),
            write("a[b] c", 0o644),
            write("50%", 0o644),
            write("grp w", 0o664),
            relative,
        ] {
            let (ok, text) = ssh_g(&cfg);
            assert!(ok, "{cfg:?}: {text}");
            assert!(text.contains("\nhostname 192.0.2.9\n"), "{cfg:?}: {text}");
            assert!(text.contains("\nuser alice\n"), "{cfg:?}: {text}");
        }

        let (ok, text) = ssh_g(&root.path().join("gone d/ssh_config"));
        assert!(!ok, "{text}");
        assert!(text.contains("Can't open user config file"), "{text}");
    }

    /// Asked of the real ssh: a destination two jumps deep behind a config
    /// whose path has a space. Through the link every jump helper reads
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
        let link = link_in(&private_dir(runtime.path()).unwrap(), &cfg).unwrap();
        assert!(shell_safe(&link) || !shell_safe(runtime.path()));
        let linked = run(&link);
        assert!(!linked.contains("Can't open user config file"), "{linked}");
        assert!(linked.contains("Connection refused"), "{linked}");
        // Made once, reused after.
        assert_eq!(
            link_in(&private_dir(runtime.path()).unwrap(), &cfg).unwrap(),
            link
        );
    }
}
