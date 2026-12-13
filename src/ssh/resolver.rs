use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

use super::host::SshHost;

/// Resolves SSH config hosts.
pub trait HostResolver: Send + Sync {
    fn list_hosts(&self) -> Result<Vec<String>>;
    fn resolve_host(&self, name: &str) -> Result<SshHost>;
}

/// Default resolver using `~/.ssh/config` (or `SSHUB_SSH_CONFIG` / `SSH_LAUNCHER_SSH_CONFIG`) and `ssh -G`.
#[derive(Debug, Clone)]
pub struct SshConfigResolver {
    config_path: PathBuf,
    /// Where a relative `Include` path resolves. OpenSSH reads every user
    /// config (`-F` included) with relative includes under `~/.ssh`, whatever
    /// directory the including file sits in.
    include_base: PathBuf,
}

impl Default for SshConfigResolver {
    fn default() -> Self {
        Self::with_config_path(ssh_config_path().unwrap_or_else(|_| expand_tilde("~/.ssh/config")))
    }
}

impl SshConfigResolver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_config_path(path: impl Into<PathBuf>) -> Self {
        Self {
            config_path: path.into(),
            include_base: expand_tilde("~/.ssh"),
        }
    }

    /// Tests stand in a temp dir for `~/.ssh`.
    #[cfg(test)]
    fn with_include_base(mut self, dir: impl Into<PathBuf>) -> Self {
        self.include_base = dir.into();
        self
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }
}

impl HostResolver for SshConfigResolver {
    fn list_hosts(&self) -> Result<Vec<String>> {
        if !self.config_path.exists() {
            return Ok(Vec::new());
        }
        let mut hosts = Vec::new();
        collect_host_aliases(&self.config_path, &self.include_base, &mut hosts, 0);
        Ok(hosts)
    }

    fn resolve_host(&self, name: &str) -> Result<SshHost> {
        // `ssh -G` has no `--`: a name like `-oLocalCommand=id` would be read
        // as an option, so only a plain alias may reach it.
        if name.starts_with('-') {
            anyhow::bail!("refusing to resolve option-like host name {name:?}");
        }
        let output = Command::new("ssh")
            .arg("-F")
            .arg(&self.config_path)
            .args(["-G", name])
            .output()
            .with_context(|| format!("failed to run ssh -G for host {name}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("ssh -G failed for {name}: {stderr}");
        }

        let stdout =
            String::from_utf8(output.stdout).context("ssh -G output is not valid UTF-8")?;
        Ok(parse_ssh_g_output(name, &stdout))
    }
}

/// Expand leading `~` using `$HOME`.
pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from(path));
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home_dir()
            .map(|home| home.join(rest))
            .unwrap_or_else(|| PathBuf::from(path));
    }
    PathBuf::from(path)
}

/// Resolve SSH config path from `SSHUB_SSH_CONFIG` (or `SSH_LAUNCHER_SSH_CONFIG`) or `~/.ssh/config`.
pub fn ssh_config_path() -> Result<PathBuf> {
    Ok(ssh_config_env_override().unwrap_or_else(|| expand_tilde("~/.ssh/config")))
}

/// The config `SSHUB_SSH_CONFIG` (or `SSH_LAUNCHER_SSH_CONFIG`) names, if
/// set and not blank.
pub fn ssh_config_env_override() -> Option<PathBuf> {
    config_override(|key| std::env::var_os(key))
}

/// Made absolute: the path is handed to processes that outlive this one or
/// read it from elsewhere (a link to it, a detached tunnel).
fn config_override(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    ["SSHUB_SSH_CONFIG", "SSH_LAUNCHER_SSH_CONFIG"]
        .into_iter()
        .filter_map(var)
        .find(|path| !path.to_string_lossy().trim().is_empty())
        .map(|path| std::path::absolute(&path).unwrap_or_else(|_| path.into()))
}

/// Split a config line into its keyword and arguments the way OpenSSH does:
/// the keyword is case-insensitive and ends at whitespace or `=`, and the
/// arguments start after whitespace with at most one `=` among it, so
/// `Host web`, `Host=web`, `Host = web` and `Host =web` all give `web`.
fn split_keyword(line: &str) -> (&str, &str) {
    let end = line
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(line.len());
    let (keyword, rest) = line.split_at(end);
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest);
    (keyword, rest.trim_start())
}

/// Parse `Host` aliases from ssh config content.
///
/// Excludes `Host *`, `Host !*`, negated patterns, and wildcard aliases.
pub fn parse_host_aliases(config: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    for (keyword, args) in config.lines().filter_map(config_line) {
        if keyword.eq_ignore_ascii_case("host") {
            hosts.extend(args.iter().filter_map(|a| listable_host_alias(a)));
        }
    }
    hosts
}

/// One config line as OpenSSH reads it: the keyword and its arguments, split
/// by [`split_config_args`]. `None` for a blank or comment line, and for an
/// unclosed quote, which ssh refuses.
fn config_line(raw: &str) -> Option<(&str, Vec<String>)> {
    let line = raw.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (keyword, rest) = split_keyword(line);
    Some((keyword, split_config_args(rest)?))
}

/// Collect `Host` aliases from `path`, following `Include` directives (the
/// plain [`parse_host_aliases`] only sees the top-level file). A relative
/// include resolves against `include_base` at every depth, as in OpenSSH.
/// Bounded recursion guards against Include cycles.
fn collect_host_aliases(path: &Path, include_base: &Path, out: &mut Vec<String>, depth: u8) {
    const MAX_DEPTH: u8 = 16;
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    for (keyword, args) in content.lines().filter_map(config_line) {
        if keyword.eq_ignore_ascii_case("host") {
            out.extend(args.iter().filter_map(|a| listable_host_alias(a)));
        } else if keyword.eq_ignore_ascii_case("include") {
            for token in args {
                for inc in expand_include_token(&token, include_base) {
                    collect_host_aliases(&inc, include_base, out, depth + 1);
                }
            }
        }
    }
}

/// Split a config line's arguments the way OpenSSH's `argv_split` does:
/// whitespace separates words, except inside single or double quotes, which
/// group their contents (`Include "my dir/*.conf"` is one path) and are
/// dropped. A quote may open or close in the middle of a word, as in a shell.
/// A backslash is dropped before a quote or another backslash, and before a
/// space outside quotes (`my\ dir`); any other backslash is kept. A `#` that
/// starts a word outside quotes begins a comment; inside a word or quotes it
/// is literal (`Include "team#1.conf"`).
///
/// Returns `None` when a quote is never closed: ssh refuses such a line
/// ("invalid quotes"), so the caller skips it.
fn split_config_args(args: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = args.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let escaped =
                chars.next_if(|&n| matches!(n, '"' | '\'' | '\\') || (n == ' ' && quote.is_none()));
            current.push(escaped.unwrap_or('\\'));
            in_word = true;
            continue;
        }
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                in_word = true;
            }
            None if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            None if c == '#' && !in_word => break,
            None => {
                current.push(c);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_word {
        out.push(current);
    }
    Some(out)
}

/// Resolve one `Include` token to concrete file paths: expand `~`, resolve a
/// relative path against `base_dir`, and expand `*`/`?` globs in any path
/// component (`config.d/*.conf`, `conf.d/*/hosts.conf`). Like glob(3), which
/// OpenSSH uses, a wildcard never matches a leading dot.
fn expand_include_token(token: &str, base_dir: &Path) -> Vec<PathBuf> {
    let expanded = expand_tilde(token);
    let path = if expanded.is_absolute() {
        expanded
    } else {
        base_dir.join(expanded)
    };

    let is_glob = |name: &str| name.contains('*') || name.contains('?');
    let has_glob = path
        .components()
        .any(|c| c.as_os_str().to_str().is_some_and(is_glob));
    if !has_glob {
        return vec![path];
    }

    let mut matches = vec![PathBuf::new()];
    for component in path.components() {
        match component.as_os_str().to_str() {
            Some(pattern) if is_glob(pattern) => {
                let mut next = Vec::new();
                for dir in &matches {
                    let Ok(entries) = fs::read_dir(dir) else {
                        continue;
                    };
                    next.extend(
                        entries
                            .flatten()
                            .filter(|e| {
                                e.file_name().to_str().is_some_and(|n| {
                                    (!n.starts_with('.') || pattern.starts_with('.'))
                                        && wildcard_match(pattern, n)
                                })
                            })
                            .map(|e| e.path()),
                    );
                }
                matches = next;
            }
            _ => {
                for m in &mut matches {
                    m.push(component);
                }
            }
        }
    }
    // glob(3) sorts whole path strings: `team-a/x` before `team/x`.
    matches.sort_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    matches
}

/// Minimal shell-style wildcard match supporting `*` (any run) and `?` (one).
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    // DP over (pattern index, text index).
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                c => dp[i - 1][j - 1] && c == t[j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}

/// One unquoted `Host` argument as a listable alias: patterns that aren't a
/// concrete host (wildcards, negations) are dropped, and so is a quoted name
/// with whitespace, which OpenSSH rejects as having invalid characters.
fn listable_host_alias(alias: &str) -> Option<String> {
    if alias.is_empty()
        || alias.starts_with('!')
        || alias.contains(['*', '?'])
        || alias.contains(char::is_whitespace)
    {
        return None;
    }
    Some(alias.to_string())
}

/// Parse `ssh -G` stdout into [`SshHost`].
pub fn parse_ssh_g_output(name: &str, output: &str) -> SshHost {
    let mut host = SshHost::new(name);
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.to_ascii_lowercase().as_str() {
            "hostname" => host.hostname = Some(value.to_string()),
            "user" => host.user = Some(value.to_string()),
            "port" => host.port = value.parse().ok(),
            "proxyjump" if value != "none" => host.proxy_jump = Some(value.to_string()),
            "proxycommand" => host.has_proxy_command = true,
            "identityfile" if host.identity_file.is_none() => {
                host.identity_file = Some(value.to_string());
            }
            "forwardagent" => {
                host.forward_agent = Some(value.eq_ignore_ascii_case("yes"));
            }
            "remotecommand" if value != "none" => {
                host.remote_command = Some(value.to_string());
            }
            _ => {}
        }
    }
    host
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(relative: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative)
    }

    #[test]
    fn expand_tilde_replaces_home_prefix() {
        let _home = crate::test_env::lock_home();
        let prev = std::env::var_os("HOME");
        std::env::set_var("HOME", "/tmp/test-home");
        assert_eq!(
            expand_tilde("~/.ssh/config"),
            PathBuf::from("/tmp/test-home/.ssh/config")
        );
        // Restore so this fixed value can't leak into other tests.
        match prev {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn parse_host_aliases_reads_fixture() {
        let config = fs::read_to_string(fixture("tests/fixtures/ssh_config")).unwrap();
        let hosts = parse_host_aliases(&config);
        assert_eq!(
            hosts,
            vec![
                "dev-local".to_string(),
                "staging-app".to_string(),
                "prod-db-01".to_string(),
            ]
        );
    }

    #[test]
    fn list_hosts_follows_include_directives_and_globs() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let inc_dir = dir.path().join("config.d");
        std::fs::create_dir(&inc_dir).unwrap();

        // Top-level config: one direct host + a glob include + a relative include.
        let top = dir.path().join("config");
        write!(
            std::fs::File::create(&top).unwrap(),
            "Host direct\n    HostName 10.0.0.1\nInclude config.d/*.conf\nInclude extra.conf\n"
        )
        .unwrap();
        write!(
            std::fs::File::create(inc_dir.join("work.conf")).unwrap(),
            "Host work\n    HostName 10.0.0.5\n"
        )
        .unwrap();
        write!(
            std::fs::File::create(dir.path().join("extra.conf")).unwrap(),
            "Host extra\n    HostName 10.0.0.9\n"
        )
        .unwrap();

        let resolver = SshConfigResolver::with_config_path(top).with_include_base(dir.path());
        let mut hosts = resolver.list_hosts().unwrap();
        hosts.sort();
        assert_eq!(hosts, vec!["direct", "extra", "work"]);
    }

    #[test]
    fn host_lines_with_spaced_equals_list_only_the_aliases() {
        // OpenSSH accepts `keyword = value` and `keyword =value`; the `=` is a
        // separator, not part of the first alias.
        let config = "Host = spaced\nHost =glued\nhost\t=\ttabbed\nHost= tight\n";
        assert_eq!(
            parse_host_aliases(config),
            vec!["spaced", "glued", "tabbed", "tight"]
        );
    }

    #[test]
    fn include_glob_matches_in_directory_components() {
        // OpenSSH expands a glob in any component: `conf.d/*/hosts.conf`.
        let dir = tempfile::tempdir().unwrap();
        for team in ["alpha", "beta"] {
            let sub = dir.path().join("conf.d").join(team);
            fs::create_dir_all(&sub).unwrap();
            fs::write(sub.join("hosts.conf"), format!("Host {team}-box\n")).unwrap();
        }
        let top = dir.path().join("config");
        fs::write(&top, "Include conf.d/*/hosts.conf\n").unwrap();

        let resolver = SshConfigResolver::with_config_path(top).with_include_base(dir.path());
        assert_eq!(
            resolver.list_hosts().unwrap(),
            vec!["alpha-box", "beta-box"]
        );
    }

    #[test]
    fn include_with_spaced_equals_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().join("config");
        fs::write(&top, "Host top\nInclude = extra.conf\nInclude =more.conf\n").unwrap();
        fs::write(dir.path().join("extra.conf"), "Host extra\n").unwrap();
        fs::write(dir.path().join("more.conf"), "Host more\n").unwrap();

        let resolver = SshConfigResolver::with_config_path(top).with_include_base(dir.path());
        assert_eq!(resolver.list_hosts().unwrap(), vec!["top", "extra", "more"]);
    }

    #[test]
    fn include_with_quoted_path_containing_spaces_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("my dir");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("a.conf"), "Host quoted-a\n").unwrap();
        fs::write(sub.join("b.conf"), "Host quoted-b\n").unwrap();
        fs::write(dir.path().join("plain.conf"), "Host plain\n").unwrap();
        let top = dir.path().join("config");
        fs::write(
            &top,
            "Include \"my dir/a.conf\" plain.conf 'my dir/b.conf'\nInclude \"my dir/*.conf\"\n",
        )
        .unwrap();
        let hosts = SshConfigResolver::with_config_path(&top)
            .with_include_base(dir.path())
            .list_hosts()
            .unwrap();
        assert_eq!(
            hosts,
            ["quoted-a", "plain", "quoted-b", "quoted-a", "quoted-b"]
        );
    }

    #[test]
    fn include_line_with_unclosed_quote_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.conf"), "Host from-a\n").unwrap();
        fs::write(dir.path().join("b.conf"), "Host from-b\n").unwrap();
        let top = dir.path().join("config");
        fs::write(&top, "Include a.conf \"b.conf\nInclude b.conf\n").unwrap();
        let hosts = SshConfigResolver::with_config_path(&top)
            .with_include_base(dir.path())
            .list_hosts()
            .unwrap();
        assert_eq!(hosts, ["from-b"]);
    }

    #[test]
    fn split_config_args_follows_quoting() {
        let args = |a: &str| split_config_args(a).unwrap();
        assert_eq!(args("a b"), ["a", "b"]);
        assert_eq!(args("\"a b\" c"), ["a b", "c"]);
        assert_eq!(args("'a b'"), ["a b"]);
        assert_eq!(args("\"a b\"/c.conf"), ["a b/c.conf"]);
        assert_eq!(args("\"\""), [""]);
        // Verified against ssh: a backslash is dropped before a quote or
        // another backslash, and before a space outside quotes. Any other
        // backslash stays.
        assert_eq!(args(r"my\ dir/a.conf b"), ["my dir/a.conf", "b"]);
        assert_eq!(args(r#"a\"b \'c \\d"#), [r#"a"b"#, "'c", r"\d"]);
        assert_eq!(args(r#""a\"b" 'c\'d' "e\\f""#), [r#"a"b"#, "c'd", r"e\f"]);
        assert_eq!(args(r#"a\ "b c""#), ["a b c"]);
        assert_eq!(args(r"a\bc"), [r"a\bc"]);
        assert_eq!(args(r#""a\ b""#), [r"a\ b"]);
        assert_eq!(args(r"x\"), [r"x\"]);
        assert_eq!(args("   "), Vec::<String>::new());
        // An unclosed quote makes ssh reject the line.
        assert_eq!(split_config_args("a \"b"), None);
        assert_eq!(split_config_args("'a b"), None);
        assert_eq!(split_config_args(r#""a\""#), None);
        assert_eq!(split_config_args(r"'a\'"), None);
        // `#` starts a comment only at the start of an unquoted word.
        assert_eq!(args("a # b \"c"), ["a"]);
        assert_eq!(args("a#b \"c#d\" '#e'"), ["a#b", "c#d", "#e"]);
        assert_eq!(args("a \"b\"#c"), ["a", "b#c"]);
    }

    #[test]
    fn a_relative_include_resolves_under_the_ssh_dir_at_any_depth() {
        // OpenSSH resolves a relative Include against `~/.ssh`, also inside
        // an included file in a subdirectory.
        let dir = tempfile::tempdir().unwrap();
        let inc = dir.path().join("config.d");
        fs::create_dir(&inc).unwrap();
        fs::write(inc.join("team.conf"), "Include shared.conf\n").unwrap();
        fs::write(dir.path().join("shared.conf"), "Host shared\n").unwrap();
        fs::write(inc.join("shared.conf"), "Host wrong-dir\n").unwrap();
        let top = dir.path().join("config");
        fs::write(&top, "Include config.d/team.conf\n").unwrap();
        let resolver = SshConfigResolver::with_config_path(&top).with_include_base(dir.path());
        assert_eq!(resolver.list_hosts().unwrap(), vec!["shared"]);

        // A config outside the ssh dir still resolves includes under it.
        let elsewhere = tempfile::tempdir().unwrap();
        let top = elsewhere.path().join("config");
        fs::write(&top, "Include shared.conf\n").unwrap();
        let resolver = SshConfigResolver::with_config_path(&top).with_include_base(dir.path());
        assert_eq!(resolver.list_hosts().unwrap(), vec!["shared"]);
    }

    #[test]
    fn a_quoted_include_with_a_hash_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("team#1.conf"), "Host team-one\n").unwrap();
        fs::write(dir.path().join("team#2.conf"), "Host team-two\n").unwrap();
        let top = dir.path().join("config");
        fs::write(
            &top,
            "Include \"team#1.conf\" # comment\nInclude team#2.conf\nHost dev-lab # comment\n",
        )
        .unwrap();
        let resolver = SshConfigResolver::with_config_path(&top).with_include_base(dir.path());
        assert_eq!(
            resolver.list_hosts().unwrap(),
            vec!["team-one", "team-two", "dev-lab"]
        );
    }

    #[test]
    fn include_glob_skips_dotfiles_unless_the_pattern_starts_with_a_dot() {
        // glob(3), which OpenSSH uses, never lets `*` match a leading dot.
        let dir = tempfile::tempdir().unwrap();
        let inc = dir.path().join("config.d");
        fs::create_dir(&inc).unwrap();
        fs::write(inc.join("real.conf"), "Host real\n").unwrap();
        fs::write(inc.join(".old.conf"), "Host stale\n").unwrap();

        let top = dir.path().join("config");
        fs::write(&top, "Include config.d/*\n").unwrap();
        let resolver = SshConfigResolver::with_config_path(&top).with_include_base(dir.path());
        assert_eq!(resolver.list_hosts().unwrap(), vec!["real"]);

        fs::write(&top, "Include config.d/.*.conf\n").unwrap();
        assert_eq!(resolver.list_hosts().unwrap(), vec!["stale"]);
    }

    #[test]
    fn parse_host_aliases_skips_wildcards_and_negation() {
        let config = r#"
Host *
    ForwardAgent yes

Host !*
    ProxyJump bastion

Host *.example.com
    User deploy

Host dev-*
    User dev

Host valid-one valid-two
    HostName example.com
"#;
        let hosts = parse_host_aliases(config);
        assert_eq!(
            hosts,
            vec!["valid-one".to_string(), "valid-two".to_string()]
        );
    }

    #[test]
    fn parse_ssh_g_output_reads_fixture() {
        let output = fs::read_to_string(fixture("tests/fixtures/ssh_g/dev-local.txt")).unwrap();
        let host = parse_ssh_g_output("dev-local", &output);
        assert_eq!(
            host,
            SshHost {
                name: "dev-local".to_string(),
                hostname: Some("localhost".to_string()),
                user: Some("dev".to_string()),
                port: Some(22),
                proxy_jump: None,
                identity_file: None,
                forward_agent: None,
                remote_command: None,
                certificate_file: None,
                has_proxy_command: false,
            }
        );
    }

    #[test]
    fn parse_ssh_g_output_extracts_proxyjump_and_identityfile() {
        let output = r#"
host jump-host
hostname jump.example.com
user jumper
port 2222
proxyjump bastion.example.com
identityfile /home/user/.ssh/id_ed25519
identityfile /home/user/.ssh/id_rsa
"#;
        let host = parse_ssh_g_output("jump-host", output);
        assert_eq!(host.hostname.as_deref(), Some("jump.example.com"));
        assert_eq!(host.user.as_deref(), Some("jumper"));
        assert_eq!(host.port, Some(2222));
        assert_eq!(host.proxy_jump.as_deref(), Some("bastion.example.com"));
        assert_eq!(
            host.identity_file.as_deref(),
            Some("/home/user/.ssh/id_ed25519")
        );
    }

    #[test]
    fn resolve_host_refuses_option_like_names() {
        let resolver = SshConfigResolver::with_config_path("/nonexistent/config");
        assert!(resolver.resolve_host("-oLocalCommand=id").is_err());
    }

    #[test]
    fn parse_ssh_g_output_records_proxycommand_presence_only() {
        let host = parse_ssh_g_output("h", "hostname x\nproxycommand cloudflared access ssh %h\n");
        assert!(host.has_proxy_command);
        assert!(host.proxy_jump.is_none());
    }

    #[test]
    fn parse_ssh_g_output_extracts_forwardagent_and_remotecommand() {
        let output = r#"
hostname example.com
user admin
port 22
forwardagent yes
remotecommand tmux attach
"#;
        let host = parse_ssh_g_output("test", output);
        assert_eq!(host.forward_agent, Some(true));
        assert_eq!(host.remote_command.as_deref(), Some("tmux attach"));
    }

    #[test]
    fn parse_ssh_g_output_forwardagent_no_sets_false() {
        let output = "forwardagent no\n";
        let host = parse_ssh_g_output("test", output);
        assert_eq!(host.forward_agent, Some(false));
    }

    #[test]
    fn parse_ssh_g_output_remotecommand_none_leaves_none() {
        let output = "remotecommand none\n";
        let host = parse_ssh_g_output("test", output);
        assert_eq!(host.remote_command, None);
    }

    /// Differential test against the real OpenSSH client: every alias we list
    /// must be one `ssh -G` resolves back to the block it came from. Guards the
    /// hand-rolled `Host` line parser — the one part of resolution sshub does
    /// itself, since OpenSSH has no "enumerate hosts" mode to copy.
    #[test]
    fn listed_aliases_round_trip_through_real_ssh() {
        use std::io::Write;
        if Command::new("ssh").arg("-V").output().is_err() {
            crate::test_support::tool_missing("ssh");
            return;
        }

        // Each entry: the config block, and the hostname `ssh -G` must report
        // for every alias the block declares.
        let cases: &[(&str, &str)] = &[
            ("Host plain\n    HostName 10.0.0.1\n", "10.0.0.1"),
            ("Host \"quoted\"\n    HostName 10.0.0.2\n", "10.0.0.2"),
            ("Host\ttabbed\n\tHostName 10.0.0.3\n", "10.0.0.3"),
            ("Host=equals\n    HostName 10.0.0.4\n", "10.0.0.4"),
            (
                "Host trailing # comment\n    HostName 10.0.0.5\n",
                "10.0.0.5",
            ),
            ("Host multi-a multi-b\n    HostName 10.0.0.6\n", "10.0.0.6"),
            (
                "Host mixed \"mixed-q\"\n    HostName 10.0.0.7\n",
                "10.0.0.7",
            ),
        ];

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        let mut f = std::fs::File::create(&path).unwrap();
        for (block, _) in cases {
            writeln!(f, "{block}").unwrap();
        }
        drop(f);

        let resolver = SshConfigResolver::with_config_path(&path);
        let listed = resolver.list_hosts().unwrap();

        // Nothing silently dropped: one alias per name declared across all blocks.
        assert_eq!(listed.len(), 9, "listed aliases: {listed:?}");

        for alias in &listed {
            let expected = cases
                .iter()
                .find(|(block, _)| block.contains(alias.as_str()))
                .map(|(_, hostname)| *hostname)
                .unwrap_or_else(|| panic!("listed alias {alias:?} matches no config block"));
            let host = resolver
                .resolve_host(alias)
                .unwrap_or_else(|e| panic!("ssh -G rejected listed alias {alias:?}: {e}"));
            assert_eq!(
                host.hostname.as_deref(),
                Some(expected),
                "alias {alias:?} resolved to the wrong block"
            );
        }
    }

    /// Every listed alias must resolve, through real `ssh -G`, to the HostName
    /// of a block OpenSSH actually read; `expected` is alias -> HostName.
    fn assert_aliases_resolve_via_ssh(config: &Path, expected: &[(&str, &str)]) {
        let resolver = SshConfigResolver::with_config_path(config);
        let listed = resolver.list_hosts().unwrap();
        for alias in &listed {
            let host = resolver
                .resolve_host(alias)
                .unwrap_or_else(|e| panic!("ssh -G rejected listed alias {alias:?}: {e}"));
            let want = expected.iter().find(|(a, _)| a == alias).map(|(_, h)| *h);
            assert_eq!(
                host.hostname.as_deref(),
                want.or(Some("<not declared>")),
                "listed alias {alias:?}: ssh resolves it to a different block"
            );
        }
        assert_eq!(listed.len(), expected.len(), "listed aliases: {listed:?}");
    }

    /// `keyword = value` forms checked against real `ssh -G`. The Include path
    /// is absolute and comes first: ssh resolves a relative one against
    /// `~/.ssh`, and an Include after a `Host` line only applies to that block.
    #[test]
    fn spaced_equals_round_trip_through_real_ssh() {
        if Command::new("ssh").arg("-V").output().is_err() {
            crate::test_support::tool_missing("ssh");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let extra = dir.path().join("extra.conf");
        fs::write(&extra, "Host extra\n    HostName 10.0.1.3\n").unwrap();
        let top = dir.path().join("config");
        let cfg = format!(
            "Include ={}\nHost = spaced\n    HostName 10.0.1.1\nHost =glued\n    HostName 10.0.1.2\n",
            extra.display()
        );
        fs::write(&top, cfg).unwrap();
        assert_aliases_resolve_via_ssh(
            &top,
            &[
                ("spaced", "10.0.1.1"),
                ("glued", "10.0.1.2"),
                ("extra", "10.0.1.3"),
            ],
        );
    }

    /// Quoted and backslash-escaped `Include` paths checked against real `ssh -G`.
    #[test]
    fn quoted_include_round_trip_through_real_ssh() {
        if Command::new("ssh").arg("-V").output().is_err() {
            crate::test_support::tool_missing("ssh");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir(d.join("my dir")).unwrap();
        fs::write(
            d.join("my dir/one.conf"),
            "Host one\n    HostName 10.0.3.1\n",
        )
        .unwrap();
        fs::write(
            d.join("my dir/two.conf"),
            "Host two\n    HostName 10.0.3.2\n",
        )
        .unwrap();
        fs::write(
            d.join("my dir/three.conf"),
            "Host three\n    HostName 10.0.3.3\n",
        )
        .unwrap();
        fs::write(
            d.join("odd\"name.conf"),
            "Host odd\n    HostName 10.0.3.4\n",
        )
        .unwrap();
        let top = d.join("config");
        let cfg = format!(
            "Include \"{0}/my dir/one.conf\"\nInclude '{0}/my dir/two.conf'\n\
             Include {0}/my\\ dir/three.conf\nInclude {0}/odd\\\"name.conf\n",
            d.display()
        );
        fs::write(&top, cfg).unwrap();
        assert_aliases_resolve_via_ssh(
            &top,
            &[
                ("one", "10.0.3.1"),
                ("two", "10.0.3.2"),
                ("three", "10.0.3.3"),
                ("odd", "10.0.3.4"),
            ],
        );
    }

    /// A `#` inside a quoted or a word's Include path checked against real
    /// `ssh -G`.
    #[test]
    fn hash_in_include_path_round_trip_through_real_ssh() {
        if Command::new("ssh").arg("-V").output().is_err() {
            crate::test_support::tool_missing("ssh");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::write(
            d.join("team#1.conf"),
            "Host team-one\n    HostName 192.0.2.71\n",
        )
        .unwrap();
        fs::write(
            d.join("team#2.conf"),
            "Host team-two\n    HostName 192.0.2.72\n",
        )
        .unwrap();
        let top = d.join("config");
        let cfg = format!(
            "Include \"{0}/team#1.conf\" # comment\nInclude {0}/team#2.conf\n",
            d.display()
        );
        fs::write(&top, cfg).unwrap();
        assert_aliases_resolve_via_ssh(
            &top,
            &[("team-one", "192.0.2.71"), ("team-two", "192.0.2.72")],
        );
    }

    /// Include globs checked against real `ssh -G`: a glob in a directory
    /// component is followed, and `*` skips dotfiles and dot-directories.
    #[test]
    fn include_globs_round_trip_through_real_ssh() {
        if Command::new("ssh").arg("-V").output().is_err() {
            crate::test_support::tool_missing("ssh");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for (sub, host, ip) in [
            ("conf.d/alpha", "alpha-box", "10.0.2.1"),
            ("conf.d/.hidden", "hidden-box", "10.0.2.9"),
        ] {
            fs::create_dir_all(d.join(sub)).unwrap();
            fs::write(
                d.join(sub).join("hosts.conf"),
                format!("Host {host}\n    HostName {ip}\n"),
            )
            .unwrap();
        }
        fs::create_dir(d.join("inc")).unwrap();
        fs::write(
            d.join("inc/real.conf"),
            "Host real\n    HostName 10.0.2.3\n",
        )
        .unwrap();
        fs::write(
            d.join("inc/.old.conf"),
            "Host stale\n    HostName 10.0.2.4\n",
        )
        .unwrap();
        let top = d.join("config");
        let cfg = format!(
            "Include {0}/conf.d/*/hosts.conf\nInclude {0}/inc/*\n",
            d.display()
        );
        fs::write(&top, cfg).unwrap();
        assert_aliases_resolve_via_ssh(&top, &[("alpha-box", "10.0.2.1"), ("real", "10.0.2.3")]);
    }

    #[test]
    fn list_hosts_missing_config_returns_empty() {
        let dir = std::env::temp_dir().join(format!("sshub-missing-{}", std::process::id()));
        let path = dir.join("config");
        let resolver = SshConfigResolver::with_config_path(&path);
        assert!(!path.exists());
        assert!(resolver.list_hosts().unwrap().is_empty());
    }

    #[test]
    fn ssh_config_override_is_taken_from_the_env_and_made_absolute() {
        let path = fixture("tests/fixtures/ssh_config");
        // A fake environment: the real one is shared by every test thread.
        let env = |vars: Vec<(&'static str, std::ffi::OsString)>| {
            move |key: &str| vars.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone())
        };
        assert_eq!(
            config_override(env(vec![
                ("SSHUB_SSH_CONFIG", " ".into()),
                ("SSH_LAUNCHER_SSH_CONFIG", path.clone().into()),
            ])),
            Some(path)
        );
        assert_eq!(
            config_override(env(vec![("SSHUB_SSH_CONFIG", "rel d/ssh_config".into())])),
            Some(std::env::current_dir().unwrap().join("rel d/ssh_config"))
        );
        assert_eq!(config_override(env(Vec::new())), None);
    }
}
