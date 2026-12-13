pub mod agent;
pub mod cert;
mod config_wrapper;
mod export;
mod host;
mod import;
mod keyfile;
pub mod probe;
mod resolver;
pub mod test_connect;

pub use export::{
    atomic_write_with_backup, export_launcher_hosts, export_launcher_hosts_to, exported_conf_path,
    exported_conf_path_in, render_launcher_hosts,
};
#[cfg(test)]
pub(crate) use host::openssh_default_config;
pub use host::{
    build_mosh_alias_argv, build_mosh_argv, build_mosh_from_ssh_argv, build_ssh_alias_argv,
    build_ssh_argv, destination_problem, inject_mosh_ssh_accept_new, safe_ssh_target,
    try_with_ssh_config, with_ssh_config, without_remote_command, SshHost,
};
pub use import::{
    compute_ssh_config_hash, import_ssh_config, materialize_ssh_config_host,
    ssh_config_hash_has_proxy_command, sync_ssh_config_hosts, ImportReport,
};
pub use keyfile::{
    generate_key_pair, key_is_encrypted, looks_like_private_key, passphrase_matches,
    read_public_key, write_key_material,
};
pub use resolver::{
    expand_tilde, parse_host_aliases, parse_ssh_g_output, ssh_config_env_override, ssh_config_path,
    HostResolver, SshConfigResolver,
};

/// For a test that needs process-wide variables (`HOME`, runtime dirs) of its
/// own: in the test process, run the test `name` (its full path) again in a
/// child with `env` set (`None` removes the variable), assert it passed, and
/// return false; in that child, return true so the body runs there.
#[cfg(test)]
pub(crate) fn test_in_child(name: &str, env: &[(&str, Option<&std::ffi::OsStr>)]) -> bool {
    const CHILD: &str = "SSHUB_TEST_IN_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1");
    for (key, value) in env {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        };
    }
    let out = cmd.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success() && text.contains("1 passed"),
        "{name} in its child:\n{text}"
    );
    false
}
