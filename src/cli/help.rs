//! Per-command help text. `sshub <cmd> --help` prints a USAGE block scoped to
//! just that command instead of falling through to the global `sshub --help`.
//!
//! Wording mirrors `main.rs::print_help`, narrowed to one top-level command.

/// Print a short USAGE block for `cmd`. Handles the same set of commands and
/// aliases that `is_subcommand` accepts. Unrecognized commands get a one-line
/// pointer back to the global help.
pub fn print_command_help(cmd: &str) {
    match cmd {
        "team" => print_team(),
        "host" => print_host(),
        "connect" => print_connect(),
        "exec" => print_exec(),
        "list" => print_list(),
        "groups" => print_groups(),
        "group" => print_group(),
        "identity" => print_identity(),
        "tunnel" => print_tunnel(),
        "sftp" => print_sftp(),
        "audit" => print_audit(),
        "map" => print_map(),
        "tags" => print_tags(),
        "sync" => print_sync(),
        "sync-serve" => print_sync_serve(),
        "sync-enroll" => print_sync_enroll(),
        "sync-join" => print_sync_join(),
        "sync-now" => print_sync_now(),
        "sync-status" => print_sync_status(),
        "sync-review" => print_sync_review(),
        c if super::sync_admin::is_admin_command(c) => super::sync_admin::print_help(c),
        c if super::sync_phone_cmd::is_phone_command(c) => super::sync_phone_cmd::print_help(c),
        "import" => print_import(),
        "export" => print_export(),
        "completions" => print_completions(),
        "theme" => print_theme_help(None),
        other => {
            println!(
                "sshub: no per-command help for '{other}'; run `sshub --help` for the command list"
            );
        }
    }
}

fn print_host() {
    println!(
        r#"sshub host - manage launcher hosts (read/write)

USAGE:
    sshub host list    [--tag TAG]... [--group GROUP] [--sort MODE] [--format plain|json]
    sshub host show    <name> [--format plain|json]
    sshub host connect <name> [-v|--verbose] [--share-net]
    sshub host resolve <name> [--format plain|json]
    sshub host search  <query> [--format plain|json]
    sshub host add     --name NAME --address ADDR [--port N] [--username U] [--identity NAME]
                       [--group NAME]... [--tags a,b] [--proxy-jump SPEC] [--transport ssh|mosh] ...
    sshub host edit    --name NAME [--set-FIELD ... | --clear-FIELD ...]
    sshub host rename  --name NAME --new-name NEW [--strict]
    sshub host delete  --name NAME --yes
    sshub host duplicate --name NAME [--new-name NEW] [--format plain|json]
    sshub host transfer --name NAME --to PROFILE [--move] [--yes]

--sort MODE: label|last-connected|favorite|group|manual. Run `man sshub` for the
full add/edit flag list.

--share-net (connect; ssh transport only) shares this machine's network with the
host for this session: a SOCKS5 proxy on the host's 127.0.0.1 (ssh prints the
port) that reaches ports 80 and 443 from here, so a host with no DNS or way out
can `apt` or `curl` through socks5h://127.0.0.1:PORT. While the session is open
any user on the host can use it. Nothing is saved on the host. The local ssh
client must know PermitRemoteOpen (OpenSSH 8.5); an older one refuses to start
with "Bad configuration option". On a team server (space/name) it asks y/N on every
run, and is refused without a terminal.

transfer copies the host into another profile: the plan prints first, then it
asks y/N unless --yes; --move deletes the original afterwards and carries
its saved password to the destination profile.

--secret-lookup ATTR=VALUE (add; edit: --set-secret-lookup / --clear-secret-lookup)
takes the host password from the one Secret Service entry (e.g. KeePassXC) whose
attribute matches exactly, such as URL=ssh://user@host:22 or Uuid=..."#
    );
}

fn print_connect() {
    println!(
        r#"sshub connect - open an SSH session to a host (alias for `host connect`)

USAGE:
    sshub connect <name> [-v|--verbose] [--share-net]"#
    );
}

fn print_exec() {
    println!(
        r#"sshub exec - run one command on a saved host and return its exit code

USAGE:
    sshub exec <host> [OPTIONS] -- <command> [args...]
    sshub exec <host> [OPTIONS] "<command>"

OPTIONS:
    --tty                 Force a PTY (-tt) for commands that insist on one
    --timeout SECS        Kill the command after SECS and exit 124, like timeout(1)
    --format plain|json   json buffers the run as {{host, command, exit_code,
                          stdout, stderr, duration_ms}}; plain (default) streams
    -v, --verbose         Verbose ssh logging on stderr

Shell operators belong to whichever shell reads them: `sshub exec web -- ls &&
uptime` runs `ls` on the host and `uptime` at home, exactly as `ssh` does. Quote
the whole thing to send it all remotely: `sshub exec web -- 'ls && uptime'`. A
full-screen command (vim, top, less) needs `--tty`; without it there is no
terminal on the far side and it will complain or misdraw.

stdout/stderr pass through, stdin is inherited so pipes work, and the exit code
is the remote command's (ssh's own failures keep ssh's 255). Never prompts: with
no stored credential exec runs ssh in BatchMode, so an unknown host key fails
instead of waiting for a human. A per-host or ssh_config remote command is
overridden by the command given here. Session transcripts are skipped for exec —
script(1) wrapping fights redirection; use `sshub connect` when you want one.
Mosh hosts are refused: mosh has no one-shot command mode. Runs show up in
`sshub audit list --via exec`.

SAVED PASSWORDS IN A QUORUM RING: a command that needs a synced password asks a
full device with a person at the keyboard to approve it (it waits SSHUB_UNLOCK_WAIT
seconds, 120 by default; the approval is `sshub sync-review --approve <id>` or the
terminal screen of that device). It never asks the phone. For cron, tunnels and
other unattended runs open it first in the terminal screen (the run then
inherits it), or start a trust session (tab 7, then t): the phone lets this
computer open some hosts without asking for up to 90 days, and it stops 14 days
after the phone last touched any of your computers."#
    );
}

fn print_list() {
    println!(
        r#"sshub list - list launcher hosts (alias for `host list`)

USAGE:
    sshub list [--tag TAG]... [--group GROUP] [--sort MODE] [--format plain|json]"#
    );
}

fn print_groups() {
    println!(
        r#"sshub groups - list host groups (alias for `group list`, forwards flags)

USAGE:
    sshub groups [--all] [--format plain|json]"#
    );
}

fn print_group() {
    println!(
        r#"sshub group - manage host groups

USAGE:
    sshub group list [--all] [--format plain|json]
    sshub group show <name> [--format plain|json]
    sshub group add --name NAME [--parent GROUP] [--default-identity NAME] [--sort-order N]
                    [--default-username U] [--default-port N] [--default-proxy-jump SPEC]
                    [--default-transport ssh|mosh] [--default-fwd-agent|--no-default-fwd-agent]
    sshub group edit --name NAME [--set-name ...] [--set-parent ...] [--clear-parent]
                     [--set-default-identity ...] [--clear-default-identity] [--set-sort-order N]
                     [--set-default-FIELD ... | --clear-default-FIELD]
                     [--set-default-fwd-agent | --no-default-fwd-agent]
    sshub group delete --name NAME --yes
    sshub group transfer --name NAME --to PROFILE [--with-hosts] [--move] [--yes]

FIELD is username, port, proxy-jump, transport or fwd-agent. A member host
inherits each default it leaves empty. transfer copies the group into another
profile (--with-hosts brings its member hosts along); the plan prints first,
then it asks y/N unless --yes; --move deletes the originals afterwards and
carries the moved hosts' saved passwords to the destination profile."#
    );
}

fn print_identity() {
    println!(
        r#"sshub identity - manage SSH identities

USAGE:
    sshub identity list                  [--format plain|json]
    sshub identity show   <name>         [--format plain|json]
    sshub identity add    --name NAME [--username U] [--private-key PATH]
                          [--certificate PATH] [--password-stdin]
    sshub identity edit   --name NAME [--set-name ...] [--set-username ...] [--clear-username]
                          [--set-private-key ...] [--clear-private-key]
                          [--set-certificate ...] [--clear-certificate]
                          [--password-stdin] [--clear-password]
    sshub identity delete --name NAME --yes
    sshub identity agent-remove --name NAME
    sshub identity transfer --name NAME --to PROFILE [--move] [--yes]

transfer copies the identity into another profile (the key path only; --move
also carries its saved passphrase); the plan prints first, then it asks y/N
unless --yes."#
    );
}

fn print_tunnel() {
    println!(
        r#"sshub tunnel - manage SSH tunnels

USAGE:
    sshub tunnel list                [--format plain|json]
    sshub tunnel show   <id>         [--format plain|json]
    sshub tunnel create --host NAME --type local|remote|dynamic --local-port P
                        [--remote-host H] [--remote-port P] [--label L] [--keep-alive]
    sshub tunnel start  <id>         [--foreground]
    sshub tunnel stop   <id>
    sshub tunnel delete <id> --yes
    sshub tunnel transfer <id> --to PROFILE [--move] [--yes]

<id> accepts a tunnel id, label, or local port. Detached tunnels record a PID
file and are not visible to the TUI tunnel manager (and vice versa). transfer
copies the tunnel into another profile; the plan prints first, then it asks
y/N unless --yes."#
    );
}

fn print_sftp() {
    println!(
        r#"sshub sftp - one-shot SFTP file operations (direct hosts only; ProxyJump unsupported)

USAGE:
    sshub sftp ls     <host> [remote-path] [--format plain|json]
    sshub sftp get    <host> <remote-path> [local-path] [--recursive]
    sshub sftp put    <host> <local-path> [remote-path] [--recursive]
    sshub sftp rm     <host> <remote-path> [--recursive] --yes
    sshub sftp mkdir  <host> <remote-path>
    sshub sftp rename <host> <from> <to>
    sshub sftp chmod  <host> <octal-mode> <remote-path>

<host> is a saved host name. rm is destructive and requires --yes; --recursive
descends into directories.

A saved password that is synced in a Quorum ring is asked of another full device
with a person at the keyboard (SSHUB_UNLOCK_WAIT seconds, 120 by default; approve
with `sshub sync-review --approve <id>`). See `sshub exec --help` for unattended runs."#
    );
}

fn print_audit() {
    println!(
        r#"sshub audit - inspect the connection audit log

USAGE:
    sshub audit list  [--status all|ok|fail|retry]
                      [--via all|connect|tunnel|agent|exec|broadcast]
                      [--host NAME] [--limit N] [--days N] [--format plain|json]
    sshub audit stats [--days N] [--via all|connect|tunnel|agent|exec|broadcast]
                      [--include-retry] [--format plain|json]"#
    );
}

fn print_map() {
    println!(
        r#"sshub map - the jump-host map as a Graphviz graph

USAGE:
    sshub map --dot

Prints a `digraph` of every real jump (own ProxyJump, group default, ssh_config):
you -> hop -> hop, with hosts hanging off their last hop. Jump loops are red,
raw hops dashed, a ProxyCommand is one `proxy cmd` box. Pipe it to Graphviz:
    sshub map --dot | dot -Tsvg -o map.svg"#
    );
}

fn print_tags() {
    println!(
        r#"sshub tags - list all tags in the inventory

USAGE:
    sshub tags [--format plain|json]"#
    );
}

fn print_sync() {
    println!(
        r#"sshub sync - refresh ssh_config rows in the database

USAGE:
    sshub sync"#
    );
}

fn print_sync_serve() {
    println!(
        r#"sshub sync-serve - answer one host-sync round on stdin/stdout

USAGE:
    sshub [--profile NAME] sync-serve

Run by a peer over ssh (`ssh host sshub sync-serve`); not meant for a terminal.
Stdout carries only protocol frames, the server speaks first, and one round is
served. Errors go to stderr.

EXIT CODES:
    0  round completed
    1  error"#
    );
}

fn print_sync_enroll() {
    println!(
        r#"sshub sync-enroll - existing-device side of an enrollment, on stdin/stdout

USAGE:
    sshub [--profile NAME] sync-enroll

Run by the joining device over ssh (`sshub sync-join <host>`). Roles come from
the handshake: the side that already has a ring invites, a blank side joins.
With a terminal (`ssh -t`) the four SAS words are shown on /dev/tty and
confirmed with y/n. Without one (the usual case) there is no human here: the
device never confirms as one, tells the peer it has no screen, and admits on
the strength of the authenticated ssh session; the words go to stderr for the
log only. The peer then sees that its words prove nothing.

EXIT CODES:
    0  enrolled
    1  error or refused"#
    );
}

fn print_sync_join() {
    println!(
        r#"sshub sync-join - join the ring of another device

USAGE:
    sshub [--profile NAME] sync-join <host>

<host> is a host name from the launcher list or [user@]host[:port]. It runs
`sshub sync-enroll` there over ssh. If the other end has a screen too, compare
the printed words with its words and answer y (anything else, or EOF, refuses).
If it has none, the words prove nothing: you are asked `Admit this device?`
and its identity rests on the SSH host key you verified. The host is remembered
for `sync-now`. A joining device is a view-only copy until the ring approves more.

EXIT CODES:
    0  joined
    1  failed or refused
    2  usage error"#
    );
}

fn print_sync_now() {
    println!(
        r#"sshub sync-now - sync with ring devices over ssh

USAGE:
    sshub [--profile NAME] sync-now [<device>] [--team <id|name>] [--format plain|json]

<device> is a device name or an id prefix (an ambiguous one is an error).
Without it every other ring device with a known host is synced; the rest are
listed as `skipped (no host known)` with how to record one (the hosts tab `t`, or
`sshub sync-join <host>`); a device the ring announced that is still waiting for
your approval shows as `not admitted yet`. One line per device:
    <name>: ok applied N, pending M, received R, sent S
plus `behind:` / `suspect:` device ids when a round reports them.

--team takes a team id (16 hex characters) or a team name and syncs that team's
member list and spaces; without --team the personal ring behaves exactly as before.

EXIT CODES:
    0  done (also when nothing could be attempted)
    1  a device was offline or the round failed
    2  usage error
    3  fork detected (`FORK DETECTED: <name>`)"#
    );
}

/// The text of `sshub team --help`, one line per verb.
pub fn team_help_text() -> String {
    r#"sshub team - teams: shared servers for people you work with

USAGE:
    sshub [--profile NAME] team <verb> [args] [--team <id|name>] [--json]

START A TEAM
    create       Start a new team on a hub and become its owner
    invite       Make an invite link for a new member
    approve      Approve a person who opened your invite link
    join         Join a team with an invite link
    add-device   Add another of your own devices to a team you are in

LOOK AT A TEAM
    status       Is this device up to date with the team
    list         The teams you are in
    members      Who is in a team and what each can do

MANAGE MEMBERS
    role         Change what a member can do
    remove       Remove a member, so their devices lose access
    leave        Leave a team
    forget       Drop the local copy of a team you left or were removed from
    owner-transfer
                 Hand the team to another member (--propose, --confirm, --cancel)

SERVERS
    space create Make a new space for servers
    space copy   Copy a space under a new name
    publish      Put one of your servers into a space
    unpublish    Take a server out of a space
    review       Look at pending server changes and accept or reject them

SAFETY
    recovery new      Make a recovery phrase for a team
    recovery use      Get back into a team with the phrase
    recovery replace  Replace the recovery phrase
    recovery reject   Undo a recovery that removed this computer
    policy            Show or change the team rules
    export-roster     Print the member list as signed lines for a backup hub
    hub-rekey         Move a team to a new hub key

OPTIONS (every verb):
    --json            Machine readable output
    --team <id|name>  Pick the team (16 hex characters or its name) when you are in several"#
        .to_string()
}

fn print_team() {
    println!("{}", team_help_text());
}

fn print_sync_review() {
    println!(
        r#"sshub sync-review - list, approve or reject pending sync changes

USAGE:
    sshub [--profile NAME] sync-review [--format plain|json]
    sshub [--profile NAME] sync-review (--approve <id> | --reject <id>) [--format plain|json]
    sshub [--profile NAME] sync-review --approve-all [--device ID] [--format plain|json]

Without a flag, lists each change waiting for review: an 8-digit id, the
author device, a summary, and one line per field (`[!]` marks a dangerous
field). EVERY waiting change is listed with why it waits: the reason is in
brackets after the summary (`tier`, `stale`, `resurrection`, `revoke-conflict`,
`unknown-author`) and is the `reason` field of the JSON items. A Red change
shows its ceremony (proofs present and missing). --approve / --reject take a
unique prefix (at least 6 hex digits) of an id and resolve the change the
way the TUI does: a Red change is approved only when its ceremony is complete. Approving
a share release (a requester asking this holder for a share of a credential) is the explicit
consent: the line names the requester, its full device id and the request age, and the grants
are written as the TUI confirmation would; a request older than 120 s is refused.
--approve-all approves, in one pass, every waiting change that has no ceremony (a new host's address, a rename onto a
taken name ...): for a ring that delivered thousands of changes, where one --approve call per change is not workable.
Red changes (they need their own proofs), share releases, changes of unknown authors and every change held as
revoked-author, not-holder, revoke-conflict or resurrection are left for --approve <id>;
it prints how many were approved and how many are left.
--approve-all --device <id> approves, on this device only, just the changes of that device held as stale (it was away)
that touch no address, jump host, remote command, user or key; everything else stays for --approve <id>.
Read-only otherwise; never creates a device key (approving a share release loads the existing one).

EXIT CODES:
    0  listed, approved or rejected (also when nothing is waiting)
    1  store error
    2  usage error (unknown or ambiguous id, both flags, bad option)"#
    );
}

fn print_sync_status() {
    println!(
        r#"sshub sync-status - show the sync ring (read-only)

USAGE:
    sshub [--profile NAME] sync-status [--format plain|json]

Lists your devices (name, short id, kind, state, last in sync, last change number, host if
known), the number of pending changes and the credential mode, then the saved passwords that
are exposed or not yet shared with a current full device. Never creates a device key on a
profile without a ring, which prints `No sync ring on this profile yet.`

EXIT CODES:
    0  listed
    1  error
    2  usage error
    3  a recovery of the phone is open and was not started here (it is listed; cancel it from the
       phone if the phone is not lost)"#
    );
}

fn print_import() {
    println!(
        r#"sshub import - import hosts into the launcher

USAGE:
    sshub import [--from ssh|termius|putty|mremoteng] [--dry-run] [PATH]

SOURCES:
    ssh        (default) import ~/.ssh/config; PATH ignored, --dry-run unsupported
    termius    PATH = export directory containing L00t.csv (default: auto-detected)
    putty      [PATH] = a .reg file or a sessions dir (default: ~/.putty/sessions)
    mremoteng  PATH = confCons.xml

--dry-run previews the hosts that would be imported without writing anything.
Only SSH sessions are imported; encrypted mRemoteNG passwords are not decrypted."#
    );
}

fn print_export() {
    println!(
        r#"sshub export - export launcher hosts to an ssh_config snippet

USAGE:
    sshub export [--stdout] [-o PATH]"#
    );
}

/// Help for `sshub theme`, optionally narrowed to one of its subcommands.
///
/// `theme` is dispatched before the database-backed CLI, so this is printed
/// without ever constructing a `CliContext`.
pub fn print_theme_help(sub: Option<&str>) {
    match sub {
        Some("check") => println!(
            r#"sshub theme check - validate a theme file without installing it

USAGE:
    sshub theme check <file> [--format plain|json]

The file's own directory stands in for the themes directory, so a portable
package whose child inherits from a sibling can be checked as the package it
is; a bare file name means the working directory. Unrelated *.toml files there
are read as candidate themes. A parent that came from a sibling is reported as
a warning, because installing the child alone would leave it unresolvable.

EXIT CODES:
    0  valid, possibly with warnings
    1  validation or file error
    2  wrong usage"#
        ),
        Some("list") => println!(
            r#"sshub theme list - list built-in and installed themes

USAGE:
    sshub theme list [--format plain|json]

Lists every theme the app knows, including invalid ones and user files that
collide with a reserved built-in id, each with its state and reason. A readable
themes directory always exits 0; an unreadable one exits 1."#
        ),
        Some("show") => println!(
            r#"sshub theme show - print a theme's source or its resolved form

USAGE:
    sshub theme show <id> [--resolved] [--format toml|json]

Without --resolved the theme file is printed verbatim, comments included, which
is the documented copy workflow (THEMES is the themes_dir that
`sshub theme list --format json` prints):

    sshub theme show aqua > THEMES/aqua-custom.toml
    sshub theme check THEMES/aqua-custom.toml

--resolved writes a standalone document instead: no inheritance, no references,
every value spelled out. An unknown id exits 1."#
        ),
        _ => println!(
            r#"sshub theme - inspect and validate themes (headless; no database)

USAGE:
    sshub theme check <file> [--format plain|json]
    sshub theme list         [--format plain|json]
    sshub theme show  <id>   [--resolved] [--format toml|json]

User themes live in the profile's themes/*.toml (--profile, else the last used;
~/.config/sshub/themes in compatibility mode); the file stem is the theme id.
Run `sshub theme <subcommand> --help` for details."#
        ),
    }
}

fn print_completions() {
    println!(
        r#"sshub completions - generate shell completion scripts

USAGE:
    sshub completions bash|zsh|fish [--cache PATH]"#
    );
}
