# SSHub: in-depth static review

**Revision reviewed:** [`7ffee85`](https://github.com/Petyok/SSHub/commit/7ffee857d8e759cde28cbce69900a91995b63a90), v0.23.0. Both `development` and `main` pointed to this commit when the review started. This report describes the source at that revision; it does not change the application.

## Verdict

Fix **target selection** first: SSH connections, the SFTP tab and file operations. Next protect **saved credentials and file permissions**, then tackle usability. This does not call for a TUI rewrite. The recurring problem is that different parts of the interface have different ideas of which host, path or operation the user selected.

- **P1:** The application may act on the wrong server or file, change stored data unexpectedly, or have another destructive effect. Assess before the next release.
- **P2:** A functional defect or significant usability problem identifiable from the control flow. **P3:** A localized usability or documentation problem.
- Source evidence is not evidence that an incident happened to a user. Conditional findings are identified below. The review included no build, TUI run, live SSH/SFTP connections or destructive tests. The only runtime check was of OpenSSH port semantics, using local `ssh -G` without a network connection; it was not an end-to-end SSHub test.
- Coverage: terminal/PTY, connection setup and effective configuration, dashboard and pickers, imports/profiles/SQLite, SFTP/tunnels, and CLI/installer/release behavior. Six GPT-6.2 Astra (ultra) agents conducted the review. Six GPT-6.1 Sol (ultra) agents contributed some initial findings before the switch. This does not imply that every line or platform was reviewed.

**First pass:** 41 findings (6 P1, 30 P2, 5 P3). **Second pass:** 26 additions (3 P1, 23 P2); see the separate section below.

**Third pass:** 21 additions (2 P1, 17 P2, 2 P3). **Cross-check:** 7 additions. **Operational review:** 7 additions. **Additional scenarios:** 7. **Acceptance review:** 4 additions. **Final recovery and help review:** 6 additions. **Total:** 119 entries, including 14 P1s. These are scenarios and related cross-checks, not 119 independent defects. Some require isolated verification; use the priorities, not the raw count, to plan fixes.

### Three workstreams for small, independent pull requests

**First five fixes:** `EXTRA-P1-1` (stale SFTP dialog), `P1-01` (double-click targets the wrong host), `P1-02` (Termius changes credential associations on a skipped conflict), `P1-03` (SFTP changes file permissions), and `W2-P1-03` (a duplicate group name exits the TUI). This order reflects how readily the scenarios arise in normal use; it is not a sign-off on the other P1s. If the release includes recursive file operations, include directory-boundary checks in the same group.

**Small fixes that do not need a UI rewrite:** disable `u` for work already handed to a worker and explain why; preserve an explicitly selected port 22; fix parsing so a literal Plus key round-trips; highlight the actual tag-filter match; and correct the npm wrapper name in the hint. These changes do not replace a defined queue lifecycle or stable target IDs.

| Order | Scope | Release criterion |
| --- | --- | --- |
| 1 | **Act on the target the user sees:** SSH↔SFTP navigation, host clicks, the queue and open file dialogs. Avoid extra confirmation prompts on routine actions. Prevent silent target or path changes, and distinguish drafts from submitted work. | A mock runner receives the ID shown to and selected by the user. A stale dialog cannot submit an operation to a different session or the local filesystem. |
| 2 | **Preserve data:** respect file types and permissions in SFTP; make skipped imports read-only; bind profile reopen, migration and cleanup to an ID and generation. Verify a transfer before deleting its source. | Use a fake filesystem and keyring with two profile snapshots. A mismatch stops the operation without irreversible changes; conflicts require explicit confirmation. Do not treat SQLite and the keyring as one atomic database. |
| 3 | **Keep failures local:** a failed form submission or interrupted background operation stays in its own tab or form, without discarding the draft or other sessions. | Duplicate names and operation errors appear where they occur; other tabs and sessions keep running. |

Open issue titles were checked against [Roadmap #14](https://github.com/Petyok/SSHub/issues/14). Closed issues may contain duplicates. No issues were filed. I would not add another protocol or more automation until the routing code consistently acts on the selected host.

## P1 · 6

### P1-01. Double-clicking a host can open a neighboring server

The first click selects a row and can recenter a long list. The second click resolves the same screen coordinates, not the same host. With similarly named servers on adjacent rows, the consequence is a connection to another server, not merely the wrong highlight.

**Recommended change:** Bind a double-click to a stable host ID; cancel if the second click resolves to a different ID. In a list taller than the viewport, exercise two clicks below the midpoint without opening a real connection. The “+ add a new host” footer is also included in the list's hit test: clicking it in a long list can select a row that is not visible. Record hit regions for the displayed frame and keep the footer separate.

[`src/app/mouse.rs:224–270`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L224-L270), [`src/app/mouse.rs:401–418`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L401-L418), [`src/app/hostlist.rs:27–37`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/hostlist.rs#L27-L37), [`src/app/hostlist.rs:147–153`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/hostlist.rs#L147-L153), [`src/tui/widgets/hosts_panel.rs:416–432`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/widgets/hosts_panel.rs#L416-L432).

### P1-02. A Termius import can change the password of an entry it reports as skipped

The importer matches on name alone. It keeps the existing SSH host fields and counts the entry as skipped, yet can replace its saved password with one for a different address or user. Refreshing the same account was an intentional workaround for earlier keyring issues; it should not apply to every host with the same name. An identity name collision can likewise associate the identity, and every host that uses it, with a different key without checking its fingerprint.

**Recommended change:** Distinguish skip, refresh of the same account, and conflict. A conflict must not write anything; make refresh an explicit choice. Cover matching labels on different hosts and accounts using a fake credential store. Compare key fingerprints and offer rotation separately rather than changing a shared identity based on its label.

[`src/import/termius_csv.rs:311–334`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/import/termius_csv.rs#L311-L334), [`src/import/termius_csv.rs:369–375`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/import/termius_csv.rs#L369-L375), [`src/app/import.rs:95–102`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/import.rs#L95-L102), [`src/import/termius_csv.rs:235–285`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/import/termius_csv.rs#L235-L285).

### P1-03. Overwriting a file via SFTP can change its permissions

Uploads and downloads create a temporary file with a fixed or platform-default mode. Replacing the original transfers that mode to the final file. Depending on the environment, a previously executable file can lose its execute bits, or a private file can become more broadly accessible.

**Recommended change:** Create private temporary files and apply the intended permissions before renaming. By default, do not broaden an existing file's permissions. Define the policy for new files as well. Verify ordinary overwrites against synthetic files with known permissions in isolation.

[`src/sftp/transport.rs:600–644`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L600-L644), [`src/sftp/transport.rs:660–675`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L660-L675), [`src/sftp/transport.rs:698–709`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L698-L709), [`src/sftp/transport.rs:772–825`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L772-L825).

### P1-04. “SFTP for this host” can open a browser connected to a different server

When the active shell and an existing SFTP connection belong to different hosts, the command switches to the existing SFTP tab without comparing hosts or asking the user. Even with no SFTP browser open, the live SSH tab is resolved by display name against the current inventory. If an alias has been reassigned, it no longer identifies the connected endpoint. This is a risk of acting on the wrong files, not evidence that an unauthorized transfer occurred.

**Recommended change:** Never silently reuse a tab for another host. Show both addresses and let the user keep the current queue or open the intended host. The reverse SFTP → SSH action should also honor the named side: the [handler](https://github.com/Petyok/SSHub/blob/7ffee85/src/app/sftp.rs#L1088-L1109) uses the primary right-hand host even when the left-hand remote server has focus.

[`src/keybinds.rs:315–324`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/keybinds.rs#L315-L324), [`src/app/sftp.rs:877–892`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L877-L892), [`src/tui/screens/sftp.rs:261–269`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/sftp.rs#L261-L269).

### P1-05. Removing an item from the displayed SFTP queue does not cancel submitted work

`u` edits the queue shown in the UI, but the worker already holds a copy. An entry can disappear while the batch is running and still execute. A separate inconsistency affects relays: a new queue assembled during a relay does not start automatically when the relay finishes, unlike a queue assembled during an ordinary batch.

**Recommended change:** Represent drafts, submitted items and completed items separately. Acknowledge cancellation by operation ID, or explicitly disable it for submitted work. Make relay and ordinary batch completion behave consistently.

[`src/app/sftp.rs:299–318`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L299-L318), [`src/app/sftp.rs:1154–1163`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1154-L1163), [`src/app/sftp.rs:1202–1211`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1202-L1211), [`src/app/sftp.rs:1387–1397`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1387-L1397), [`src/app/sftp.rs:1609–1624`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1609-L1624).

### P1-06. Recursive SFTP deletion does not validate the type of the selected root

The traversal checks child entries but does not apply the same type check to its root. On some servers, recursive deletion may therefore extend beyond the directory the user selected. The CLI still asks for confirmation, and the standard TUI takes the type from the displayed row's attributes. The finding concerns the root passed to recursive traversal, not every click on a symbolic link. This is conditional source evidence; no live deletion was tested.

**Recommended change:** Check the root object's type without following links before traversal. If the type is unknown, refuse the operation. Verify link-handling semantics in isolation.

[`src/cli/sftp.rs:267–292`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/sftp.rs#L267-L292), [`src/sftp/transport.rs:513–521`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L513-L521), [`src/sftp/transport.rs:853–877`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L853-L877).

## P2 · 30

### P2-01. Pressing Enter on an exact workspace search can overwrite the workspace

With a layout already active, the Save row appears immediately above the matching workspace. Typing resets selection to Save, and Enter does not ask before replacing the saved layout. The row is labeled; the problem is the default action, not a hidden control.

**Recommended change:** Open an exact match by default. Make Save As and Replace separate actions. Test selecting a saved layout while another layout is active, not only from an empty dashboard.

[`src/app/workspaces.rs:73–96`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/workspaces.rs#L73-L96), [`src/app/workspaces.rs:114–126`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/workspaces.rs#L114-L126), [`src/app/session_picker.rs:284–307`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session_picker.rs#L284-L307), [`src/store/workspaces.rs:32–42`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/workspaces.rs#L32-L42), [`src/app/tests/workspaces.rs:70–82`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tests/workspaces.rs#L70-L82).

### P2-02. OpenSSH configuration can override an explicitly chosen port 22

SSHub stores the resolved port but omits it from the SSH arguments specifically when it is `22`. The UI can therefore show `22` while the connection uses a different configured port. A saved OpenSSH alias should still inherit its own configuration. Separate tunnel and export paths also omit port 22. Export additionally drops an explicit `ForwardAgent no` even though it promises to preserve effective settings.

**Recommended change:** When a port was explicitly resolved, pass it regardless of its numerical value. Sol verified this behavior locally with `ssh -G` and no network connection. Add a regression check that uses OpenSSH with a temporary configuration.

[`src/app/util.rs:454–463`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/util.rs#L454-L463), [`src/ssh/host.rs:34–43`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/host.rs#L34-L43), [`src/tunnel/spawn.rs:74–80`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/spawn.rs#L74-L80), [`src/ssh/export.rs:108–145`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/export.rs#L108-L145).

### P2-03. The resolver and launcher read different OpenSSH configurations for the default profile

The resolver always adds `-F`; the launcher deliberately omits it for the native configuration path. Settings found only in the system configuration can therefore apply at launch but not during address/port resolution or import. The code does not indicate the same discrepancy for an explicitly selected file. Conversely, in ad hoc TUI mode, the selected profile's SSH configuration is not passed to the process.

**Recommended change:** Share the file-selection policy between the launcher and resolver. Check that the commands resolve equivalent settings without opening a connection.

[`src/ssh/resolver.rs:65–76`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/resolver.rs#L65-L76), [`src/ssh/host.rs:131–176`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/host.rs#L131-L176), [`src/app/adhoc.rs:130–185`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/adhoc.rs#L130-L185).

### P2-04. Profile migration can change inherited connection settings

By default, the wizard proposes only groups to which a host directly belongs. Without a parent group, migration flattens the hierarchy and copies the host's unset fields as they stand. Values inherited from the parent are not preserved automatically.

**Recommended change:** Include the ancestor chain in the migration plan, or show which effective settings would change and offer to store those values on the host. Cover two levels of groups and inherited settings.

[`src/app/profile_migration.rs:185–210`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/profile_migration.rs#L185-L210), [`src/store/transfer.rs:882–900`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L882-L900), [`src/store/transfer.rs:1009–1030`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1009-L1030), [`src/store/group_defaults.rs:91–100`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/group_defaults.rs#L91-L100).

### P2-05. Deleting an identity overlooks groups that use it as their default

The normal guard checks only direct host references. If a group provides the identity, deletion clears that group's default via the foreign key. Subsequent connections may use a different key or fail.

**Recommended change:** Check both kinds of references as part of the same transaction as the deletion. Name the affected groups when refusing the action. The transfer code already has a separate group-reference check.

[`src/store/identities.rs:105–125`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/identities.rs#L105-L125), [`src/store/identities.rs:174–185`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/identities.rs#L174-L185), [`src/store/migrate.rs:18–24`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/migrate.rs#L18-L24), [`src/store/transfer.rs:1415–1424`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1415-L1424).

### P2-06. SFTP tries only the first address returned by DNS

When the first address is unreachable, SFTP does not try another usable IPv4 or IPv6 address. A normal SSH session can therefore work while SFTP to the same server fails.

**Recommended change:** Try the candidate addresses within one overall timeout and preserve a useful error explaining the failure.

[`src/sftp/transport.rs:407–421`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L407-L421).

### P2-07. The TUI can reject a working SSH installation when `which` is absent

Failure to launch the helper is treated as evidence that SSH or Mosh is missing. In the same situation, the CLI tries to launch the target program, as it should. A similar check can also block a local shell.

**Recommended change:** Rely on the actual spawn error, or use the same nonessential preflight check everywhere. Test with an isolated `PATH` containing a stub `ssh` but no `which`.

[`src/app/connect.rs:76–99`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/connect.rs#L76-L99), [`src/cli/host.rs:184–197`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L184-L197), [`src/app/session_spawn.rs:26–45`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session_spawn.rs#L26-L45).

### P2-08. Copying after autoscroll changes logical line breaks

A selection entirely inside the viewport respects soft wrapping. A selection that extends offscreen inserts an LF after every screen row. The same long command or log line can therefore produce different clipboard text at different window sizes.

**Recommended change:** Build copied text with the same soft-wrap-aware logic in both paths. Compare clipboard contents at two viewport sizes without sending the copied text to a shell.

[`src/session/mod.rs:468–477`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L468-L477), [`src/session/mod.rs:491–523`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L491-L523).

### P2-09. Some key combinations reach the PTY without their modifiers

The encoder uses modifier information for arrow keys, but not for Backspace, Delete, Insert, Page Up/Down or function keys. The application running inside the terminal receives a different action.

**Recommended change:** Check the actual xterm/OpenSSH terminal conventions and add table-driven tests for supported combinations while preserving SSHub's own bindings.

[`src/session/keys.rs:17–42`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/keys.rs#L17-L42), [`src/app/session.rs:147–156`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L147-L156).

### P2-10. Search and tag filters can leave a matching host inside a collapsed group

The filter counts the match, but navigation reapplies the saved collapse state. Users must manually expand groups to find the host they just searched for.

**Recommended change:** Temporarily expand the paths to matches while a filter is active; restore the original state when the search ends.

[`src/app/hostlist.rs:646–660`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/hostlist.rs#L646-L660), [`src/app/hostlist.rs:684–706`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/hostlist.rs#L684-L706), [`src/app/keys.rs:868–878`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L868-L878).

### P2-11. Help still shows old shortcuts after a key is rebound

Built-in help uses static labels for search and Quick Connect even though runtime dispatch uses the user's key bindings. The help filter also searches the old labels. The profiles screen already supplies the actual binding.

**Recommended change:** Give help, hints and search a common source of `KeyAction` and context data. Test both a rebound action and a disabled binding.

[`src/tui/screens/help.rs:417–429`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/help.rs#L417-L429), [`src/tui/screens/help.rs:787–825`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/help.rs#L787-L825), [`src/app/keys.rs:542–550`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L542-L550).

### P2-12. `sshub <command> --help` requires a working configuration and opens the database

Inventory and several other commands select a profile, load the configuration and open the database before they parse a request for help. This makes help fail on a damaged profile and can create profile files. Top-level help and the separate theme path are unaffected.

**Recommended change:** Dispatch help before application bootstrap. Preserve `exec`'s handling of flags after `--`.

[`src/main.rs:92–97`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/main.rs#L92-L97), [`src/cli/mod.rs:47–60`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/mod.rs#L47-L60), [`src/cli/context.rs:31–51`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/context.rs#L31-L51).

### P2-13. A failed `host edit` can still modify part of the record

The CLI saves host fields and any supplied secret before resolving the new group names. A group lookup error returns a nonzero exit status but does not undo the earlier write.

**Recommended change:** Validate references before writing, commit fields and memberships in one transaction, and coordinate rollback of credential writes. Check that a failed command leaves the initial state intact.

[`src/cli/host.rs:572–586`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L572-L586), [`src/cli/host.rs:815–819`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L815-L819).

### P2-14. A removed alias remains in the inventory and can resolve to a different address

Resync attempts to resolve every previously imported name and trusts a successful `ssh -G`. OpenSSH also accepts plain names without an alias stanza. A deleted or renamed alias can therefore remain selectable and use its bare name plus default settings.

**Recommended change:** Do not change the endpoint without an explicit decision when the source entry disappears. Mark the entry as detached and preserve tags and notes. Cover both removal and renaming.

[`src/ssh/import.rs:23–45`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/import.rs#L23-L45), [`src/ssh/resolver.rs:65–85`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/resolver.rs#L65-L85), [`src/hosts/loader.rs:17–33`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/hosts/loader.rs#L17-L33).

### P2-15. A normal local shell exit looks like a connection failure

A local shell has no successful SSH authentication flag. After the shell exits, the renderer checks that flag, so the final screen is hidden and can be replaced by a connection-failed message.

**Recommended change:** Track successful local process startup separately from SSH authentication. Preserve the final screen and report a neutral exit status.

[`src/app/session_spawn.rs:64–76`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session_spawn.rs#L64-L76), [`src/session/mod.rs:767–782`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L767-L782), [`src/session/render.rs:75–80`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/render.rs#L75-L80), [`src/session/render.rs:745–756`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/render.rs#L745-L756).


### P2-16. Keyboard scrolling closes an SSH tab after the session ends

When an established session ends, its last screen stays visible. The keyboard handler checks whether the session has ended and closes the tab before it reaches the scrollback handler. The mouse wheel still scrolls.

**Suggested fix:** Keep navigation and copying available after exit; give closing the tab its own action.

[`src/session/render.rs:75–80`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/render.rs#L75-L80), [`src/app/session.rs:96–114`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L96-L114), [`src/app/session.rs:130–145`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L130-L145), [`src/app/session.rs:709–710`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L709-L710).

### P2-17. Tunnels ignore the SSH certificate configured for an identity

Interactive SSH passes the certificate path; the tunnel passes only the key path. A separately located certificate will not work unless OpenSSH discovers it automatically or an external configuration supplies it.

**Suggested fix:** Build shared transport options in one place and add tunnel-specific flags separately. Compare the argument lists produced for both commands in a test.

[`src/app/util.rs:467–476`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/util.rs#L467-L476), [`src/ssh/host.rs:45–53`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/host.rs#L45-L53), [`src/tunnel/spawn.rs:87–96`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/spawn.rs#L87-L96).

### P2-18. Deleting a profile does not report incomplete keyring cleanup

The profile files and registry entry can be removed while the keyring is unavailable. Errors when listing entries or deleting secrets are discarded, so the result does not tell the user whether cleanup needs another attempt.

**Suggested fix:** Report profile deletion and secret cleanup separately; retain only the identifiers required for a retry, not the secrets.

[`src/profile/mod.rs:880–901`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L880-L901), [`src/profile/mod.rs:917–923`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L917-L923), [`src/profile/mod.rs:971–975`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L971-L975).

### P2-19. Starting a second instance can interfere with profile deletion

Profile deletion takes a state lock, but startup recovery for staged directories runs outside that lock. If they overlap, recovery can restore a directory before deletion has finished, leaving it outside the registry, or interfere with cleanup.

**Suggested fix:** Use the same lock for recovery and state changes. Validate with isolated profiles, two processes and controlled synchronization points.

[`src/profile/mod.rs:514`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L514), [`src/profile/mod.rs:609–611`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L609-L611), [`src/profile/mod.rs:643–664`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L643-L664), [`src/profile/mod.rs:827–883`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L827-L883).

### P2-20. SFTP uses a display name as a filesystem path

Valid Unix filenames may contain bytes that are not valid UTF-8. The display string replaces those bytes, and the same string is then used to build paths for transfer, rename and deletion. A file can become inaccessible, or its displayed name can resolve to a different file.

**Suggested fix:** Keep the original `OsString` or `PathBuf` for filesystem operations. Use lossy text only for display and distinguish entries with identical labels.

[`src/app/sftp.rs:365–390`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L365-L390), [`src/app/sftp.rs:1664–1669`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1664-L1669), [`src/sftp/transport.rs:459–471`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L459-L471), [`src/sftp/model.rs:544–582`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/model.rs#L544-L582).

### P2-21. Custom keybinding conflict checks use the wrong contexts

The editor infers an action’s mode from its name prefix. For instance, Workspaces is available in a session but is classified as a dashboard action for conflict checks. The editor can therefore accept two bindings that overlap at runtime, where the earlier handler consumes the key.

**Suggested fix:** Declare each action’s contexts explicitly. Check for overlap against the actual dispatch order.

[`src/app/keys.rs:17–29`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L17-L29), [`src/app/keys.rs:1484–1496`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L1484-L1496), [`src/app/session.rs:29–52`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L29-L52).

### P2-22. Audit search cannot find matches older than the latest 500 entries

Search loads at most the 500 newest events in the chosen time range and filters only those events. “No events match the filter” does not disclose that limit. The older entries have not been deleted.

**Suggested fix:** Paginate the results or filter the full range. If the cap remains, show what was searched and provide a way to load more.

[`src/app/audit.rs:147–172`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/audit.rs#L147-L172), [`src/store/hosts.rs:673–701`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/hosts.rs#L673-L701), [`src/tui/screens/audit.rs:97–106`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/audit.rs#L97-L106).

### P2-23. `db purge` omits some of the user data it deletes from its confirmation

The confirmation help lists hosts, groups, identities, tunnels, audit records and credentials. The operation removes the entire database, which also contains snippets and saved workspaces.

**Suggested fix:** List every affected category before confirmation and explain how to make a backup. Never use a working profile to test purge.

[`src/main.rs:117–125`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/main.rs#L117-L125), [`src/store/migrate.rs:621–629`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/migrate.rs#L621-L629), [`src/store/migrate.rs:832–838`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/migrate.rs#L832-L838), [`src/lib.rs:148–159`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L148-L159).

### P2-24. Migration backup rotation can delete a manually named file

Rotation selects files by prefix, treats an invalid suffix as an old timestamp and removes entries beyond the retention limit. Manually named copies with that prefix can be rotated out.

**Suggested fix:** Separate automatic snapshots from manual backups, or require a regular file whose full name matches the generated format.

[`src/store/migrate.rs:116–140`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/migrate.rs#L116-L140).

### P2-25. SFTP does not warn when a configured connection route is unsupported

The SFTP capability check covers ProxyJump but not every route specified in OpenSSH configuration. For affected configurations, SSH and SFTP can take different routes without telling the user.

**Suggested fix:** Use the same resolved route model for both transports and reject unsupported routes before connecting.

[`src/sftp/transport.rs:69–76`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L69-L76), [`src/sftp/transport.rs:404–419`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L404-L419), [`src/app/test_connect.rs:547–553`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/test_connect.rs#L547-L553).

### P2-26. The audit can record a bastion as `direct`, and a failed login as a recent connection

The CLI honors inherited settings when connecting but logs some fields from the original record. An attempt, rather than successful authentication, can also update recents. This does not necessarily mean that the CLI exit code is wrong.

**Suggested fix:** Track the last attempt and last successful connection separately. Log the same resolved endpoint that the launcher used.

[`src/cli/host.rs:157–171`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L157-L171), [`src/cli/host.rs:253–289`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L253-L289), [`src/cli/host.rs:303–323`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L303-L323), [`src/app/connect.rs:204–254`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/connect.rs#L204-L254).

### P2-27. Typing in the tag filter can leave the wrong tag selected

An active tag stays in the list even when it does not match the query. Typing selects the first row after “all”, which may be that old tag rather than a match. Enter can then close the filter without the intended change; Space can deactivate the old tag.

**Suggested fix:** Separate pinned active tags from search results and select an actual match first. Cover the case where a tag is already active.

[`src/app/tags.rs:14–30`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tags.rs#L14-L30), [`src/app/tags.rs:48–86`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tags.rs#L48-L86), [`src/app/tags.rs:105–128`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tags.rs#L105-L128).

### P2-28. The active host can disappear from the terminal tab bar

With multiple sessions, a tab strip replaces the single endpoint label. It draws from the first tab and does not scroll. When the strip overflows, the active tab can be offscreen to the right while other sessions’ names remain visible.

**Suggested fix:** Keep the active endpoint visible. Scroll the tab strip, shorten inactive labels and indicate hidden tabs.

[`src/session/render.rs:316–350`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/render.rs#L316-L350), [`src/session/render.rs:399–404`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/render.rs#L399-L404).

### P2-29. The upstream parser can lose characters at certain PTY read boundaries

The parser processes output in read-sized chunks. When handling incomplete UTF-8, the pinned `vte` version counts all valid bytes as consumed even though it emits only one character. The existing comparison feeds identical chunk boundaries to both implementations and therefore misses a defect they share. This is a finding from dependency source, not a replay result.

**Suggested fix:** Test that ordinary UTF-8 text produces identical output whether supplied whole or split into chunks. Then verify a dependency update or adjust the boundaries passed to the parser.

[`Cargo.lock:2829–2844`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/Cargo.lock#L2829-L2844), [`src/session/parser.rs:553–590`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/parser.rs#L553-L590), [`src/session/parser.rs:1351–1371`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/parser.rs#L1351-L1371), [upstream source](https://github.com/alacritty/vte/blob/v0.15.0/src/lib.rs#L668-L702).

### P2-30. The `sshub exec` timeout excludes credential preparation

The timer starts after the SSH process is created. Even for a host with no explicit password requirement, preparation synchronously initializes the credential store. Its own comment warns that initialization can hang if Secret Service is locked.

**Suggested fix:** Avoid touching the keyring unless needed. Apply the timeout to the whole invocation, not just the wait for the child process.

[`src/cli/exec.rs:106–121`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L106-L121), [`src/cli/exec.rs:172–218`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L172-L218), [`src/cli/exec.rs:370–387`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L370-L387), [`src/cli/context.rs:54–65`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/context.rs#L54-L65).

## P3 · 5

### P3-01. Enter does not follow an SFTP symlink to a directory

When the server returns the link’s own attributes, the listing contains a symlink without `is_dir`. The Enter handler treats it as a non-directory, so navigation links such as `current` are unusable.

**Suggested fix:** Resolve the target type on an explicit Enter action only; leave recursive traversal and deletion rules unchanged.

[`src/sftp/transport.rs:459–473`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L459-L473), [`src/sftp/model.rs:494–507`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/model.rs#L494-L507).

### P3-02. Terminal suggestions use the wrong cell widths for Unicode

The model returns an arbitrary Unicode suffix, but the renderer advances one cell per Unicode scalar value. Wide characters and combining marks can display incorrectly; PTY bytes are not corrupted.

**Suggested fix:** Render grapheme clusters using their display widths and respect pane boundaries.

[`src/app/ghost.rs:128–143`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/ghost.rs#L128-L143), [`src/session/render.rs:594–622`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/render.rs#L594-L622).

### P3-03. The npm error message recommends reinstalling the wrong package

When an optional dependency is missing, the launcher recommends `sshub`. The wrapper package is actually `sshub-tui`; `sshub` is the command it installs.

**Suggested fix:** Name the wrapper package in the message and explain that optional dependencies are required.

[`npm/wrapper/bin/sshub.js:36–43`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/npm/wrapper/bin/sshub.js#L36-L43), [`npm/build.sh:42–46`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/npm/build.sh#L42-L46).

### P3-04. The GitHub release is created without changelog text

The release job downloads the archives but references a local `CHANGELOG.md` without checking out the repository. The published v0.23.0 release body is empty. In-app release notes come from a different source.

**Suggested fix:** Check out the exact tag in the release job or pass the notes as an artifact. Require a nonempty release body before publication.

[`.github/workflows/release.yml:64–91`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/.github/workflows/release.yml#L64-L91), [upstream source](https://github.com/Petyok/SSHub/releases/tag/v0.23.0).

### P3-05. Some SFTP search fields ignore pasted text

The SFTP host picker and filename filter accept typed text. On the SFTP tab, the bracketed-paste handler does not route pasted text to these fields.

**Suggested fix:** Route both typing and pasting to the active field. Cover a query containing spaces and Unicode.

[`src/app/sftp.rs:101–110`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L101-L110), [`src/app/mouse.rs:40–84`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L40-L84).

## How to split the fixes

1. **Act on the target the user saw.** Preserve host IDs between frames, keep the SFTP ID or endpoint visible, and store the original path separately from its label. Cover narrow terminals, click-triggered recentering and reopening SFTP.
2. **Make queue and overwrite status truthful.** Check the staged → dispatched → done transitions and how cancellation is acknowledged. Use a test transport and temporary files, not a personal profile or live servers.
3. **Plan migrations and imports before writing.** Show conflicts involving hosts, credentials, key fingerprints and inherited defaults up front. Cancellation or failure must leave existing records untouched.
4. **Use one effective connection model.** Align the settings used by SSH, alias resolution, tunnels and export. Check OpenSSH semantics against a local reference, without connecting. The audit must distinguish a recorded attempt from a confirmed login.
5. **Use one action map for UI polish.** Help, runtime dispatch, footer hints and the keybinding editor should agree on which keys work in which contexts. Keep ended terminals readable and test with variable-width Unicode.

**Next verification step:** For P1 findings, start by looking for confirming evidence and counterexamples in the source. Add isolated regression tests in the corresponding fix branches. Do not close defects on the strength of this static report alone.


## Second pass: transactions, dialogs and background processes

Astra 6.2 Ultra reviewed the same revision in this follow-up pass. It did not launch the application or open any connections. Findings that depend on a second instance or a particular environment are conditional.

### W2-P1-01. Resetting the database does not isolate credentials left behind by an unverified keyring cleanup

If the keyring is unavailable or the old database cannot be read, the reset reports a warning but still deletes the database. Entries left in the credential store can then be associated with records in a new database under the same profile. This is a risk of linking the wrong credentials, not evidence that a secret was used.

**Suggested fix:** Require confirmation that cleanup succeeded, or atomically switch to a new credential namespace when creating the database. Verify the behavior with a fake keyring; do not read real secrets.

[`src/lib.rs:105–159`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L105-L159), [`src/profile/mod.rs:382–389`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L382-L389).

### W2-P1-02. A transfer can act on a different record from the one the user approved

Transfer plans identify hosts, identities and groups by name. When applying a plan, SSHub takes a fresh snapshot and resolves the name again. If another instance has replaced a record with one of the same name since the preview, the transfer can affect the replacement. Checking only the latest snapshot does not establish that it matches the preview.

**Suggested fix:** Include the source record ID and revision and the destination profile ID in the approved plan. Ask for confirmation again if any of them no longer match.

[`src/store/transfer.rs:39–54`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L39-L54), [`src/store/transfer.rs:608–645`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L608-L645), [`src/store/transfer.rs:773–808`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L773-L808), [`src/store/transfer.rs:1525–1546`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1525-L1546).

### W2-P1-03. A failed group save can close SSHub and its sessions

The database enforces unique group names. In the group manager, a duplicate can cause a write error that escapes the form and reaches the application runtime; the application's `Drop` implementation then closes the embedded sessions. The inline group control is different: it can reuse an existing name.

**Suggested fix:** Handle the SQLite error inside the form, keep the user's draft and explain the conflict. A preliminary duplicate check alone is not enough.

[`src/store/migrate.rs:17–20`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/migrate.rs#L17-L20), [`src/app/groups.rs:264–274`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/groups.rs#L264-L274), [`src/app/groups.rs:302–350`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/groups.rs#L302-L350), [`src/lib.rs:583–597`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L583-L597), [`src/app/mod.rs:1418–1422`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mod.rs#L1418-L1422).

### W2-P2-01. Broadcast confirmation truncates the command and hides some targets

The command, target count and group name share one line, which can be truncated. The target list does not scroll outside edit mode, but dispatch uses the full command and every selected host. Esc in the editor does not revert selection changes, despite its label.

**Suggested fix:** Show the target count separately and let users scroll through the full command and addresses. Make Esc restore the previous selection or label it “Back.” This UI fix need not change how commands run.

[`src/tui/screens/broadcast.rs:779–823`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/broadcast.rs#L779-L823), [`src/tui/screens/broadcast.rs:858–871`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/broadcast.rs#L858-L871), [`src/app/broadcast.rs:467–479`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/broadcast.rs#L467-L479), [`src/app/broadcast.rs:513–546`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/broadcast.rs#L513-L546).

### W2-P2-02. Deleting a tunnel in another window can leave a running forward with no controls

The CLI stops detached tunnels, but it does not own a child process started by another TUI instance. For compatibility with an older editing workflow, synchronization deliberately ignores a missing row. The process can therefore keep running until its owner stops, even though the controls are gone. A cross-profile transfer has a related gap: unlike the CLI, the TUI does not check that profile for detached tunnels.

**Suggested fix:** Show orphaned forwards and allow users to stop them. Distinguish a versioned change to a definition from a deletion and reconcile live processes against the database. Bind the running process to an immutable instance ID rather than assuming that a reused row number denotes the same tunnel.

[`src/app/tunnels.rs:829–850`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tunnels.rs#L829-L850), [`src/cli/tunnel.rs:169–179`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/tunnel.rs#L169-L179), [`src/tui/screens/tunnels.rs:125–131`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/tunnels.rs#L125-L131), [`src/tunnel/mod.rs:624–629`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/mod.rs#L624-L629), [`src/app/profile_transfer.rs:572–587`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/profile_transfer.rs#L572-L587), [`src/store/transfer.rs:1599–1614`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1599-L1614), [`src/cli/transfer.rs:346–364`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/transfer.rs#L346-L364).

### W2-P2-03. A background authentication prompt can displace a terminal in a split pane

A background check can open the shared `AuthPrompt` and change the active session. If that session is not already in the layout, pane synchronization replaces the terminal in the active pane. Closing the prompt does not restore the old layout.

**Suggested fix:** Queue pending prompts on their session tabs and let the user choose the session before responding. Restore both focus and the pane layout when the prompt closes.

[`src/app/auth.rs:23–29`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/auth.rs#L23-L29), [`src/app/auth.rs:70–82`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/auth.rs#L70-L82), [`src/app/auth.rs:128–143`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/auth.rs#L128-L143), [`src/lib.rs:417–423`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L417-L423), [`src/app/panes.rs:336–370`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/panes.rs#L336-L370).

### W2-P2-04. Move removes a host's saved command history without a separate warning

Command history belongs to the host row. A transfer can copy selected audit records but not this separate history. Removing the source host also removes its history.

**Suggested fix:** Before confirmation, say how much history will be deleted. Offer a separate, opt-in history transfer that respects the user's privacy.

[`src/store/migrate.rs:221–229`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/migrate.rs#L221-L229), [`src/store/transfer.rs:1168–1193`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1168-L1193), [`src/store/transfer.rs:1581–1597`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1581-L1597).

### W2-P2-05. An invalid local `exec` flag before `--` can be ignored

Unknown flags are rejected only when there is no separator. With a separator present, leftover local arguments are discarded. An unrecognized timeout option, for example, can leave the command without the expected deadline.

**Suggested fix:** Before starting the command, strictly validate every argument before the separator, including the number of target names.

[`src/cli/exec.rs:43–88`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L43-L88), [`src/cli/parse.rs:41–48`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/parse.rs#L41-L48), [`src/cli/parse.rs:95–100`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/parse.rs#L95-L100).

### W2-P2-06. An older running instance can overwrite a newer installation

The update check uses the version of the running binary, then applies the cached update target to the file currently on disk. If another instance has already installed a newer release, the older instance does not recheck before replacing it.

**Suggested fix:** Lock the installation during the final update and recheck the on-disk version immediately before replacement.

[`src/update.rs:29–34`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/update.rs#L29-L34), [`src/app/update.rs:50–65`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/update.rs#L50-L65), [`src/update.rs:327–339`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/update.rs#L327-L339).

### W2-P2-07. A local npm install can report that a different installation was updated

The wrapper selects the npm update channel regardless of installation scope. The updater installs globally, leaving the project's local copy unchanged.

**Suggested fix:** Distinguish local, global and ephemeral installs. Show the update command appropriate to the selected installation and verify that installation's resulting version.

[`npm/wrapper/bin/sshub.js:62–65`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/npm/wrapper/bin/sshub.js#L62-L65), [`src/update.rs:160–215`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/update.rs#L160-L215), [`src/app/update.rs:116–118`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/update.rs#L116-L118).

### W2-P2-08. A tunnel can report readiness too early and keep resetting its retry counter

Stability is based on how long the process has lived, not whether the forward is ready. A connection attempt can run past the stability threshold and still time out, allowing successive failures to keep resetting the counter.

**Suggested fix:** Treat “started” and “ready” as separate states. Reset consecutive failures only after readiness has been confirmed.

[`src/tunnel/mod.rs:299–339`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/mod.rs#L299-L339), [`src/tunnel/mod.rs:367–373`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/mod.rs#L367-L373), [`src/config.rs:148–205`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/config.rs#L148-L205), [`src/tunnel/spawn.rs:130–144`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/spawn.rs#L130-L144).

### W2-P2-09. Pasting into a non-text control can trigger keyboard actions

Several forms translate bracketed paste into ordinary key events. When focus is on a toggle or tag selector, a space can change the selection instead of inserting text.

**Suggested fix:** Insert the paste as a single operation into the focused text field. Ignore paste elsewhere after checking the focused control's type.

[`src/app/mouse.rs:38–62`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L38-L62), [`src/app/mouse.rs:104–112`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L104-L112), [`src/app/tags.rs:88–92`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tags.rs#L88-L92), [`src/app/host_form.rs:473–479`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/host_form.rs#L473-L479).

### W2-P2-10. A false success from the destination keyring can leave a Move incomplete

The destination write is not verified by reading the result back and comparing it. If the backend reports success without saving, Move can remove a working source entry. Another importer in this project explicitly handles that backend failure.

**Suggested fix:** Verify the destination through the same backend before committing the move. Keep the original if verification is inconclusive. Test with a fake store only.

[`src/store/transfer.rs:374–395`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L374-L395), [`src/store/transfer.rs:1226–1237`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1226-L1237), [`src/import/termius_csv.rs:395–414`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/import/termius_csv.rs#L395-L414).

### W2-P2-11. Rolling back a Move can discard concurrent changes to the destination

Some destination data becomes visible before the transfer finishes. If the source must be kept because a secret transfer failed or the source changed, rollback removes the destination by ID without checking its revision. This can discard edits made to the new record in the meantime.

**Suggested fix:** Keep staged records hidden until completion, or compare revisions before rollback. Surface conflicts rather than deleting a record someone has edited.

[`src/store/transfer.rs:1211–1217`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1211-L1217), [`src/store/transfer.rs:1302–1323`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1302-L1323), [`src/store/transfer.rs:1362–1382`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/transfer.rs#L1362-L1382).

### W2-P2-12. The footer offers Cancel broadcast on tabs where it does not work

The footer advertises the action globally, but only Hosts and Map invoke its handler. Closing the window also does not guarantee cancellation of work already running.

**Suggested fix:** Separate conflicting actions and show them only where available. On Tunnels, one shortcut is claimed by both broadcast cancellation and stopping the selected tunnel; merely swapping handler priority will not fix that. Give broadcasts a visible “cancellation requested” state and terminate their local child processes.

[`src/app/keys.rs:295–323`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L295-L323), [`src/app/keys.rs:342–351`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L342-L351), [`src/app/network_map.rs:860–870`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/network_map.rs#L860-L870), [`src/tui/mod.rs:1691–1707`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/mod.rs#L1691-L1707), [`src/broadcast/mod.rs:161–169`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/broadcast/mod.rs#L161-L169), [`src/lib.rs:532–535`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L532-L535).

### W2-P2-13. Broadcast resolves credentials before the target list is confirmed

Selecting a group synchronously resolves credentials for its candidates, before the user has excluded hosts or confirmed dispatch. A candidate that will not be part of the final run can still stall the TUI.

**Suggested fix:** Build the preview without secrets. Resolve credentials only for confirmed targets, in a background task that reports failures clearly.

[`src/app/broadcast.rs:284–383`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/broadcast.rs#L284-L383), [`src/app/util.rs:29–51`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/util.rs#L29-L51), [`src/app/util.rs:125–139`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/util.rs#L125-L139).

### W2-P2-14. The TUI shows `ok` for `exec` as soon as the local process starts

The CLI records `launched` after spawning the process but does not record the eventual outcome. The TUI renders that value as a green `ok` even if the command subsequently fails or times out.

**Suggested fix:** Show “launched” as a nonfinal state and record completion separately. The `Ok` filter currently selects the literal `launched` status, while the aggregate counts both `launched` and `ok`. Update the query, statistics and labels together so genuine successes remain visible. Retain remote stderr only if the user opts in; it may contain sensitive information.

[`src/cli/exec.rs:173–195`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L173-L195), [`src/cli/exec.rs:215–252`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L215-L252), [`src/tui/screens/audit.rs:317–319`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/audit.rs#L317-L319), [`src/app/broadcast.rs:687–715`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/broadcast.rs#L687-L715).

### W2-P2-15. The terminal can silently lose typed or pasted input

On a write failure, the handler invalidates the history but does not tell the user that input was lost. The underlying writer can fail when its queue is full or disconnected.

**Suggested fix:** Do not blindly replay input. Show one rate-limited write-status indicator on the affected session tab.

[`src/app/session.rs:147–160`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L147-L160), [`src/app/mouse.rs:15–21`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L15-L21), [`src/session/pty.rs:437–453`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/pty.rs#L437-L453).

### W2-P2-16. The MFA attempt limit counts individual prompts in a single sign-in

For one process, prompts other than host-key questions share a single limit. A legitimate multistep keyboard-interactive exchange can exhaust it before the server reports even one failure.

**Suggested fix:** Count challenge steps separately from attempts. Keep a separate timeout and an overall bound for stalled exchanges. Check the behavior with synthetic prompts rather than a live connection.

[`src/session/interactive_auth.rs:126–155`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/interactive_auth.rs#L126-L155), [`src/app/auth.rs:360–379`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/auth.rs#L360-L379).

### W2-P2-17. The group or identity picker can apply an off-screen selection

Rendering always starts with the first rows that fit, but selection moves through the entire list. Enter or Space can therefore update the draft using a row the user cannot see.

**Suggested fix:** Scroll the viewport with the selected row and show its scroll position. Reuse the existing stateful picker.

[`src/tui/screens/field_picker.rs:59–74`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/field_picker.rs#L59-L74), [`src/tui/screens/field_picker.rs:104–111`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/field_picker.rs#L104-L111), [`src/app/field_picker.rs:98–117`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/field_picker.rs#L98-L117), [`src/app/field_picker.rs:137–163`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/field_picker.rs#L137-L163).

### W2-P2-18. Clicking a Keys card during scrolling can select a different identity

Rendering uses the current animated offset while mouse hit-testing calculates the row at the final scroll position. The visible card and the resolved ID can disagree until the animation finishes.

**Suggested fix:** Use clipped hit regions and stable IDs from the last rendered frame. Leave gaps between cards inactive.

[`src/tui/screens/keys.rs:168–202`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/keys.rs#L168-L202), [`src/app/mouse.rs:308–344`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L308-L344).

### W2-P2-19. Enter in a maximized log view can reach a hidden host

The host list is hidden when the Auth or SSH logs fill the screen. Mouse events are constrained there, but outside two specially handled panes Enter can still reach the common host handler. Delete does not remove a host immediately, but can open an unrelated confirmation.

**Suggested fix:** Dispatch host actions only when the corresponding host pane is visible and focused. Cover Enter with modal and zoom states in tests.

[`src/tui/mod.rs:2356–2369`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/mod.rs#L2356-L2369), [`src/app/mouse.rs:134–146`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/mouse.rs#L134-L146), [`src/app/keys.rs:383–389`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L383-L389), [`src/app/keys.rs:449–456`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L449-L456).

### W2-P2-20. Saving a large SSH configuration resolves aliases synchronously on the UI thread

The watcher calls reload inside the UI event loop. For imported and other legacy aliases, the resolver starts a process and waits for it, one alias at a time. The work grows with the alias count; no freeze duration was measured.

**Suggested fix:** Build the snapshot in a worker and cancel outdated work on the next save. Measure with a synthetic inventory.

[`src/lib.rs:602–610`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L602-L610), [`src/hosts/loader.rs:17–42`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/hosts/loader.rs#L17-L42), [`src/ssh/import.rs:23–39`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/import.rs#L23-L39), [`src/ssh/resolver.rs:65–76`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/resolver.rs#L65-L76).

### W2-P2-21. Local install and uninstall recipes use incompatible flags on macOS

The install recipe assumes GNU `install -D`, but Apple's implementation interprets `-D` differently. The uninstall recipe assumes GNU in-place `sed` syntax. The documented path is therefore unsuitable for a supported platform.

**Suggested fix:** Create directories with `mkdir -p`, use portable `install -m`, and edit configuration through a temporary file. Verify on stock macOS with an isolated `HOME`.

[`Justfile:384–415`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/Justfile#L384-L415), [`README.md:208`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/README.md#L208), [external reference](https://github.com/apple-oss-distributions/file_cmds/blob/main/install/install.1).

### W2-P2-22. The native CLI can create a forward with an unusable destination port

The CLI maps an empty or invalid destination port to `0`, saves it for local or remote forwards and passes it to OpenSSH. The TUI uses different validation and defaults. This finding concerns only the destination port, not the listening port.

**Suggested fix:** Validate the type and range before saving, using one policy for both interfaces. Format IPv6 addresses correctly.

[`src/cli/tunnel.rs:138–165`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/tunnel.rs#L138-L165), [`src/app/tunnels.rs:575–591`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/tunnels.rs#L575-L591), [`src/tunnel/spawn.rs:56–72`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/spawn.rs#L56-L72).

### W2-P2-23. Connection automation can mistake an SSH multiplexer error for success

The readiness check looks for a function identifier in debug output, but error messages also carry that identifier. This can hide connection progress too early and start actions that require a ready session.

**Suggested fix:** Match an unambiguous success signal. Test both positive and negative cases using synthetic logs.

[`src/session/mod.rs:963–975`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L963-L975), [`src/session/mod.rs:1466–1476`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L1466-L1476), [`src/lib.rs:449–451`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L449-L451), [external reference](https://github.com/openssh/openssh-portable/blob/V_10_5_P1/mux.c#L2053-L2088).


## Third pass: profile races, Map routing, and the SFTP lifecycle

This pass independently checked the duplicate-group, credential-write, and move-confirmation findings. The conditional findings need isolated verification when fixed; no network tests were run.

### W3-P1-01. A recursive copy may write outside the destination tree

The traversal skips nested source symlinks to directories, but does not apply the same type check to existing destination directories. It therefore cannot guarantee that all writes stay inside the intended tree. This is a conditional finding from the source; no transfer was run.

**Recommended change:** Define a destination policy that does not follow symlinks by default. Verify that writes stay within the intended tree and do not overwrite an existing object whose type is unknown.

[`src/sftp/worker.rs:393–454`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/worker.rs#L393-L454), [`src/sftp/worker.rs:467–486`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/worker.rs#L467-L486), [`src/sftp/transport.rs:610–644`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L610-L644).

### W3-P1-02. A stale profile picker can open one profile’s directory with another profile’s ID

The picker retains a snapshot of the selected record. Another instance can replace a record under the same display name between rendering and opening. Opening checks that the directory exists but derives the credential namespace from the old record. This is a risk of associating the wrong resources, not an observed disclosure.

**Recommended change:** Re-read the registry by immutable ID under a shared coordination mechanism and check the directory’s profile stamp. If the list has changed, ask the user to select again.

[`src/profile/picker.rs:150–157`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/picker.rs#L150-L157), [`src/lib.rs:348–355`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L348-L355), [`src/app/profile_manager.rs:148–176`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/profile_manager.rs#L148-L176), [`src/profile/mod.rs:407–434`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L407-L434).

### W3-P2-01. Log rotation can unlink an active transcript

Retention sorts files by modification time but does not exclude active writers. When multiple sessions log to the same host and rotation reaches its limit, an older open transcript can be removed. On Unix, subsequent writes to the open file descriptor will not appear in the log browser.

**Recommended change:** Exclude active segments from rotation. Test with two writers in temporary directories, without SSH.

[`src/session_log.rs:156–165`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session_log.rs#L156-L165), [`src/session_log.rs:210–236`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session_log.rs#L210-L236), [`src/session_log.rs:343–363`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session_log.rs#L343-L363).

### W3-P2-02. Recording a transcript on Linux can mask the CLI exit status

SSHub’s `script` wrapper does not tell util-linux to return the child’s exit status. SSHub reports the recorder’s status instead, so an SSH command can fail even when the recorder reports success. This conclusion does not extend to macOS.

**Recommended change:** Verify that SSHub propagates the child’s status on supported Linux systems using a synthetic local process. Document the platform differences.

[`src/session_log.rs:284–294`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session_log.rs#L284-L294), [`src/cli/host.rs:206–229`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L206-L229), [`src/cli/host.rs:303–323`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L303-L323), [upstream source](https://github.com/util-linux/util-linux/blob/v2.41/term-utils/script.c#L1077-L1086).

### W3-P2-03. An unrelated SFTP failure can cancel a relay

The worker uses one error event type for several operations. The UI cancels the current relay when any such error arrives, even if a different operation failed.

**Recommended change:** Include the connection generation, operation or queue ID, and transfer leg in each event. Cancel a relay only on its own terminal event. Test interleaved events with a fake worker.

[`src/sftp/worker.rs:165–200`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/worker.rs#L165-L200), [`src/sftp/worker.rs:305–308`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/worker.rs#L305-L308), [`src/app/sftp.rs:1505–1509`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1505-L1509), [`src/app/sftp.rs:1636–1639`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1636-L1639).

### W3-P2-04. Refreshing an SFTP directory can select a different file

Navigation and refresh share code that resets the filter but retains the row index. After refreshing the same directory, the cursor can occupy the same row while pointing at a different path.

**Recommended change:** Handle navigation and refresh separately. On refresh, preserve the filter and the selected path. If that path has disappeared, make the fallback selection explicit.

[`src/sftp/model.rs:296–351`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/model.rs#L296-L351), [`src/app/sftp.rs:1495–1501`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1495-L1501), [`src/app/sftp.rs:1559–1570`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1559-L1570).

### W3-P2-05. A stale Map test can redirect subsequent actions

The renderer shows a test result only for its current target. The handlers for opening diagnostics and choosing an identity act on any retained failure, however. After the cursor moves, either action can open a different host. It does not install a key automatically; the identity picker still follows.

**Recommended change:** Bind each auxiliary action to the visible test owner (`TestOwner`) and target ID. Otherwise use the current selection.

[`src/tui/screens/map.rs:81–87`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/map.rs#L81-L87), [`src/app/network_map.rs:1388–1439`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/network_map.rs#L1388-L1439).

### W3-P2-06. Disconnecting SFTP does not immediately stop directory preparation

Closing the browser releases its channels, but the worker does not treat channel closure as cancellation and detects the missing UI later. Directory traversal starts creating directories before it sends its first progress event. Some directories may therefore be created after disconnect, without visible status.

**Recommended change:** Pass an explicit cancellation signal from the owner and check it before every side effect. Distinguish cancellation from normal channel closure after a complete batch has been submitted. Report completed work without promising rollback.

[`src/app/sftp.rs:1421–1447`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1421-L1447), [`src/sftp/worker.rs:260–283`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/worker.rs#L260-L283), [`src/sftp/worker.rs:328–356`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/worker.rs#L328-L356), [`src/sftp/worker.rs:393–461`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/worker.rs#L393-L461), [`src/sftp/worker.rs:496–511`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/worker.rs#L496-L511).

### W3-P2-07. Saving an OpenSSH Include file may not refresh the host list

The resolver reads `Include` directives and globs, but the watcher monitors the root file’s directory and filters events by that file’s name. Editing an included file may not trigger a reload.

**Recommended change:** Update the watched paths from the parsed configuration, watch directories used by globs, and retain the last working snapshot if a file is temporarily invalid during an edit.

[`src/ssh/resolver.rs:162–183`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/resolver.rs#L162-L183), [`src/watcher.rs:65–75`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/watcher.rs#L65-L75), [`src/watcher.rs:151–164`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/watcher.rs#L151-L164), [`src/lib.rs:603–610`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L603-L610).

### W3-P2-08. In split view, scroll or mouse release can reach the wrong tab

Keyboard input changes the active index, but pane focus is recomputed only before the next frame. If a wheel or mouse-release event arrives in the same batch, its rectangle refers to the old pane while its handler uses the new session.

**Recommended change:** Route each event by stable pane and session IDs, or update focus synchronously before processing further input. Account for the frame dimensions when routing the event.

[`src/app/session.rs:538–571`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L538-L571), [`src/app/session.rs:620–650`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L620-L650), [`src/app/panes.rs:343–370`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/panes.rs#L343-L370), [`src/lib.rs:413–423`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L413-L423), [`src/lib.rs:583–599`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L583-L599).

### W3-P2-09. Map diagnostics may test the wrong endpoint when a hop overrides the user or port

The test path finds the saved entry by alias but builds the hop from the host’s original parameters. It drops overrides for that particular step even though the onward route propagates them.

**Recommended change:** Use the same endpoint and hop resolver for diagnostics and actual connections. Check each hop individually against a fixture configuration.

[`src/app/test_connect.rs:419–444`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/test_connect.rs#L419-L444), [`src/app/test_connect.rs:459–501`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/test_connect.rs#L459-L501), [`src/store/group_defaults.rs:373–395`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/group_defaults.rs#L373-L395).

### W3-P2-10. The Map’s copied connection command omits the selected OpenSSH configuration

The clipboard receives the diagnostic argument list before the profile configuration is added. The real launch does include it, so the same alias in another configuration can identify a different destination.

**Recommended change:** Copy the final arguments produced by the actual launch builder for the selected profile. If the command is only an approximation, label it as such.

[`src/app/test_connect.rs:186–200`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/test_connect.rs#L186-L200), [`src/app/test_connect.rs:296–300`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/test_connect.rs#L296-L300), [`src/broadcast/mod.rs:251–264`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/broadcast/mod.rs#L251-L264), [`src/ssh/host.rs:131–154`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/host.rs#L131-L154).

### W3-P2-11. Audit can display old records under new filters after a read error

Filter state changes before the data is read. If the read fails, the previous cached records remain, with nothing to indicate that they belong to the old filter.

**Recommended change:** Associate each result set with its filter. Show a read error and label any retained results as stale.

[`src/app/audit.rs:89–116`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/audit.rs#L89-L116), [`src/app/audit.rs:135–150`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/audit.rs#L135-L150), [`src/tui/screens/audit.rs:39–59`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/audit.rs#L39-L59), [`src/tui/screens/audit.rs:81–95`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/audit.rs#L81-L95).

### W3-P2-12. Identities that share a certificate path can display another identity’s status

Status depends on the bound key, but the cache is keyed only by the certificate path string. The last result can therefore be displayed for all identities that share that path. Changing the key in a draft does not necessarily refresh the status either.

**Recommended change:** Cache by identity and input revision, with a separate entry for the draft. Do not put secrets in the cache key. Recompute only the changed row.

[`src/app/identities.rs:36–77`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/identities.rs#L36-L77), [`src/app/identities.rs:238–247`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/identities.rs#L238-L247), [`src/tui/screens/keys.rs:201–206`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/keys.rs#L201-L206), [`src/ssh/cert.rs:410–436`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/cert.rs#L410-L436).

### W3-P2-13. A read failure during a recursive transfer can look like success

The link-handling path treats deliberately unsupported object types and failures to read object metadata alike. If there is nothing left to read, a lost connection may never reach the operation’s final status.

**Recommended change:** Distinguish expected skips from transport errors. Do not mark an operation complete if transport was lost during planning.

[`src/sftp/worker.rs:353–387`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/worker.rs#L353-L387), [`src/sftp/worker.rs:406–426`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/worker.rs#L406-L426), [`src/sftp/transport.rs:504–510`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L504-L510).

### W3-P2-14. Reconnecting SFTP loses the queue the worker retained for retry

After a disconnect the transport is no longer usable. The worker keeps jobs that have not started, but the UI has no way to reconnect to the same endpoint with its queue intact: leaving the browser clears the queue.

**Recommended change:** Keep an endpoint-specific draft across reconnections. Let the user retry selected operations only and show what already completed.

[`src/sftp/transport.rs:221–246`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L221-L246), [`src/sftp/worker.rs:303–319`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/worker.rs#L303-L319), [`src/sftp/model.rs:627–639`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/model.rs#L627-L639), [`src/app/sftp.rs:250–260`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L250-L260), [`src/app/sftp.rs:1423–1447`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1423-L1447).

### W3-P2-15. Refresh can undo completed SFTP navigation

While a directory is loading, the current working directory still names the previous location. A refresh queued behind navigation can request that previous path. Without a generation check, its later response can replace the newly selected directory.

**Recommended change:** Track the pending destination and request generation separately. Accept a refresh only for the matching path.

[`src/app/sftp.rs:1125–1139`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1125-L1139), [`src/app/sftp.rs:1401–1412`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1401-L1412), [`src/app/sftp.rs:1496–1502`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1496-L1502), [`src/app/sftp.rs:1559–1571`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1559-L1571).

### W3-P2-16. Terminal selection can survive a resize with stale coordinates

Selection is relative to the viewport. On resize, the underlying grid resets scrollback, but a drag still points at the old rows and columns. On mouse release the clipboard can receive a different passage from the one originally selected.

**Recommended change:** Cancel or remap the selection when the size or viewport actually changes. Keep positions within bounds when mapping wide grapheme clusters.

[`src/session/mod.rs:431–473`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L431-L473), [`src/session/mod.rs:1265–1271`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L1265-L1271), [`src/session/parser.rs:631–639`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/parser.rs#L631-L639), [upstream source](https://github.com/doy/vt100-rust/blob/v0.18.1/src/grid.rs#L81-L95).

### W3-P2-17. A special file can stall a normal SFTP transfer worker

The upload planner accepts non-directory objects without first checking that they are regular files. A blocking read of a special file on Unix can stall the worker before it reports progress.

**Recommended change:** Accept regular files as sources. Mark unsupported types as skipped or report an explicit error. Test type selection without opening special devices.

[`src/sftp/worker.rs:467–486`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/worker.rs#L467-L486), [`src/sftp/transport.rs:654–680`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/sftp/transport.rs#L654-L680).

### W3-P3-01. The documentation overstates source-build support

The README directs users on other platforms to build from source. Windows is outside the Linux/macOS matrix, and the tunnel implementation imports Unix APIs unconditionally. This is a source-level blocker for a normal Windows target, not the result of running Windows CI.

**Recommended change:** Name the supported Unix targets explicitly. Advertise Windows only after the required components exist and a Windows compilation check passes.

[`README.md:129–139`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/README.md#L129-L139), [`src/tunnel/spawn.rs:260–266`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/spawn.rs#L260-L266), [`src/tunnel/spawn.rs:462–469`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/spawn.rs#L462-L469), [`.github/workflows/release.yml:19–26`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/.github/workflows/release.yml#L19-L26).

### W3-P3-02. The watcher misses the first SSH configuration file created after startup

Watching is enabled only if the file already exists. Starting SSHub before setting up OpenSSH and creating the first configuration afterward may require restarting SSHub or reselecting the profile.

**Recommended change:** Watch an existing parent directory or install the watch when the file appears. Do not create user directories just to register a watcher.

[`src/lib.rs:248–252`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L248-L252), [`src/lib.rs:292–299`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L292-L299), [`src/watcher.rs:54–75`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/watcher.rs#L54-L75), [`tests/e2e/config_reload.rs:41–64`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/tests/e2e/config_reload.rs#L41-L64).

## High-value regression tests

This is a test plan, not a set of test results. Start with small offline tests; add isolated integration coverage as the fixes are implemented.

| Contract | Isolated check |
| --- | --- |
| An action targets the item displayed | Use two inert host or file IDs. Scrolling after the first click must not allow the second event to send a command to the other ID. Apply the same rule to Map and Keys. |
| File operations keep their stages separate | Interleave mock events from different operations, generations, and transfer legs. Cancellation must match its own ID; errors from another command must not contaminate this one. Require an explicit partial result and preserve the draft after reconnect. |
| Moves and cleanup preserve identity | Use two SQLite connections to a temporary profile and a fake keyring. If the data changes between preview and apply, require fresh consent. Failure must neither destroy nor rebind the original data. |
| Diagnostics match the launch | Use a small temporary OpenSSH configuration and local `ssh -G` without a connection. Compare each diagnostic hop and all exported values, not just the final command. |
| The PTY remains readable after exit | Use inert two-pane fixtures, synthetic events delivered in one frame, a mock writer that returns an error, and a clipboard sink whose contents can be inspected. Do not connect to a real host. |
| Text survives different input splits | Compare against the expected string across UTF-8 chunk boundaries and two window sizes. Check soft wraps separately from literal line feeds. Use expected bytes as the oracle, not two parsers fed the same split input. |

Isolate test data: for Move, replace **both** the current profile store and the function that opens the destination store. Changing path variables alone does not isolate the system keyring; inject a fake backend. In particular, [first-run](https://github.com/Petyok/SSHub/blob/7ffee85/tests/e2e/first_run.rs#L24-L37) and [auto-quit smoke](https://github.com/Petyok/SSHub/blob/7ffee85/tests/smoke/run_app_quit.rs#L10-L28) use temporary paths but do not substitute a keyring on the cited paths. [Credential bootstrap](https://github.com/Petyok/SSHub/blob/7ffee85/src/credentials.rs#L211-L236) probes the real backend with a service entry. This does not read saved passwords, but a temporary `HOME` does not guarantee Keychain isolation. Do not run these checks on a user's OS without a way to inject the test backend. A profile-stamp requirement must also accommodate legitimate older directories previously accepted without a stamp: verify and migrate them under lock, and reject a pre-existing stamp that does not match.

Keep the counterexamples in mind. Existing tests intentionally distinguish a safe SSH authentication signal from arbitrary Mosh text. The normal SFTP queue no longer retries the same failure in a loop. Some SFTP guards already suppress late progress and completion events. The new findings concern different conditions; they do not invalidate those safeguards.


## Cross-check: important edge cases

### QA-P1-1. Clearing history for the selected host can target a hidden selection

Settings is accessible from Map and other tabs, but the command uses the selection on the hidden Hosts tab. That selection may still point to a different server. The user does not see the host name before its history is cleared.

**Suggested fix:** Require an explicit host selection and name the host in the confirmation, or limit the command to the visible Hosts row.

[`src/app/keys.rs:148–156`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L148-L156), [`src/app/keys.rs:1756–1776`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L1756-L1776), [`src/app/types.rs:428–436`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/types.rs#L428-L436).

### QA-P2-1. The log browser cannot show the end of an ordinary log file

Logs rotate at 10 MiB by default, but the viewer loads only the first 4 MiB. It correctly marks the file as truncated; neither End nor search can reach errors further down.

**Suggested fix:** Support paging or a bounded tail view, and show which part of the file search covers.

[`src/config.rs:64–83`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/config.rs#L64-L83), [`src/log_browser.rs:108–131`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/log_browser.rs#L108-L131), [`src/app/log_browser.rs:337–347`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/log_browser.rs#L337-L347), [`src/app/log_browser.rs:509–520`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/log_browser.rs#L509-L520).

### QA-P2-2. CLI and TUI transcript size limits differ without a clear explanation

The TUI uses a writer that rotates files. The CLI allocates a path and delegates recording to the system recorder without applying the same thresholds. CLI-only logs can grow beyond the expected limits.

**Suggested fix:** Share a rotation policy, or document the difference and provide a supported way to bound CLI recordings.

[`src/session_log.rs:253–270`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session_log.rs#L253-L270), [`src/cli/host.rs:211–228`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L211-L228), [`src/cli/host.rs:303–323`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L303-L323), [`README.md:621–624`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/README.md#L621-L624).

### QA-P2-3. The Known Hosts removal preview does not show the full scope of the planned change

One ordinary OpenSSH entry can cover several names. The dry run checks some ambiguous entries but does not summarize the effect on all literal names. This finding does not apply to CA or revoked entries, which OpenSSH handles under separate restrictions.

**Suggested fix:** List all affected names from the plan before confirmation, or reject an ambiguous change.

[`src/tui/screens/known_hosts.rs:126–143`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/known_hosts.rs#L126-L143), [`src/known_hosts.rs:176–213`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/known_hosts.rs#L176-L213).

### QA-P2-4. Map cycle detection can become stale while the picker is open

The cached cycle flag survives a map refresh. If dependencies change in the meantime, saving validates the syntax but does not recheck the final graph. A newly opened picker does block cycles it can see at that point.

**Suggested fix:** Validate the stable ID, revision, and final path at save time. Ask for confirmation if the target has changed.

[`src/app/network_map.rs:776–784`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/network_map.rs#L776-L784), [`src/app/network_map.rs:1116–1143`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/network_map.rs#L1116-L1143), [`src/app/network_map.rs:1181–1192`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/network_map.rs#L1181-L1192), [`src/app/network_map.rs:1222–1263`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/network_map.rs#L1222-L1263).

### QA-P2-5. The active host form field can stay off-screen in a small terminal

The form adapts its height to the window, but scrolling follows extra hop rows rather than the active regular field. Tab can move focus off-screen, where input continues to change the draft.

**Suggested fix:** Keep the active field and the save hints visible. Derive mouse hit areas from the same viewport used for rendering.

[`src/tui/mod.rs:2449–2458`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/mod.rs#L2449-L2458), [`src/tui/screens/host_form.rs:283–320`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/host_form.rs#L283-L320), [`src/app/host_form.rs:458–479`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/host_form.rs#L458-L479), [`src/app/host_form.rs:505–515`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/host_form.rs#L505-L515).

### QA-P2-6. Saving one setting can overwrite another window’s changes to recognized fields

SSHub holds a full `AppConfig` snapshot. On save, it reloads the current TOML to preserve comments and unknown keys, then overwrites every recognized setting with values from the older snapshot.

**Suggested fix:** Save only changed fields under a lock, or check the revision and surface a conflict. Atomic replacement alone does not resolve concurrent edits.

[`src/app/keys.rs:1871–1875`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L1871-L1875), [`src/config.rs:438–466`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/config.rs#L438-L466).

### Existing safeguards to preserve

- Broadcast requires explicit confirmation, will not start with no selected targets, permits only one run at a time, and limits its worker pool. The gaps concern preview coverage and cancellation, not missing confirmation or an unlimited number of processes.
- The resolver for managed entries already rejects an invalid route. Imported or legacy aliases intentionally defer to OpenSSH. Any shared model should preserve that distinction rather than force SQLite fields onto those aliases.
- Checking a tunnel option, dismissing a form, or seeing a row disappear is not evidence that a surviving child process stopped. The sidecar test already defines useful lifecycle invariants, but it does not cover the separate tunnel manager.
- SFTP has tests for atomic content replacement and late completion events. Additional coverage should address operation identity, file modes and object types, and cancellation during preparation. A closed command channel can itself be an expected, graceful EOF.
- v0.22.3 and v0.23.0 both use launcher DB schema version 21. There is no evidence that a routine upgrade breaks the database. The release `--dry-run` checks process startup, not whether a profile or the TUI opens; plan separate smoke tests of the actual packages.


## Operational review: what happened versus what the status promises

### OPS-P1-1. Agent Remove can target the wrong key

The panel checks the displayed fingerprint and comment, but the removal ultimately uses the file named in the comment. If the file changed after successive versions of a key were loaded, matching the row does not bind the action to the original key. This is a target-selection issue, not a confirmed removal.

**Suggested fix:** Use the exact public identifier from a fresh agent listing, or verify the file fingerprint before acting. Treat the comment as a display label only.

[`src/app/keys.rs:611–644`](https://github.com/Petyok/SSHub/blob/7ffee85/src/app/keys.rs#L611-L644), [OpenSSH: ssh-add -d](https://man.openbsd.org/ssh-add#d).

### OPS-P2-1. Adding an identity with a separate certificate can report failure after a partial update

SSHub passes the certificate path as a second positional file. OpenSSH treats positional files as private keys and loads a conventionally named adjacent certificate separately. The key may therefore be added before the public certificate produces an error. An argument-level test cannot establish the agent’s final state.

**Suggested fix:** Support OpenSSH’s standard certificate location correctly. For separate paths, explain any limitations before changing the agent, and verify the resulting identity explicitly.

[`src/ssh/agent.rs:49–82`](https://github.com/Petyok/SSHub/blob/7ffee85/src/ssh/agent.rs#L49-L82), [OpenSSH source](https://github.com/openssh/openssh-portable/blob/master/ssh-add.c).

### OPS-P2-2. Turning off session logging does not stop active transcripts

The setting changes the policy for new connections. An existing session keeps writing through the writer already attached to it. The interface does not say that the setting applies only to future connections.

**Suggested fix:** Explain the scope, show how many recordings remain active, and let users stop them without automatically deleting earlier data.

[`src/app/types.rs:393–397`](https://github.com/Petyok/SSHub/blob/7ffee85/src/app/types.rs#L393-L397), [`src/app/keys.rs:1808–1815`](https://github.com/Petyok/SSHub/blob/7ffee85/src/app/keys.rs#L1808-L1815), [`src/session/mod.rs:663–675`](https://github.com/Petyok/SSHub/blob/7ffee85/src/session/mod.rs#L663-L675).

### OPS-P2-3. Ping can display an old result as current after a host’s address changes

The result carries the address, but the main loop stores it by name. Editing the address of an existing alias leaves earlier measurements in place. The worker runs sequentially and does not mark stale data; failure to launch the ping tool also looks like a missing network response.

**Suggested fix:** Key results by profile, stable ID, address, and generation. Timestamp results so they can expire, distinguish an unavailable check from no reply, and bound probe duration.

[`src/ping.rs:24–74`](https://github.com/Petyok/SSHub/blob/7ffee85/src/ping.rs#L24-L74), [`src/lib.rs:614–635`](https://github.com/Petyok/SSHub/blob/7ffee85/src/lib.rs#L614-L635), [`src/app/mod.rs:1288–1304`](https://github.com/Petyok/SSHub/blob/7ffee85/src/app/mod.rs#L1288-L1304).

### OPS-P2-4. Testing a host draft does not apply all inherited settings

The draft consults groups for jump hosts, but takes the final port, user, and identity from the form. A blank field can mean “inherit” when saved yet resolve to a different endpoint or account during the test. The intentionally password-free check is not a full authentication test.

**Suggested fix:** Use the same effective connection descriptor for the form and the test. Verify the generated arguments against a dummy profile without making a connection.

[`src/app/test_connect.rs:203–236`](https://github.com/Petyok/SSHub/blob/7ffee85/src/app/test_connect.rs#L203-L236), [`src/app/test_connect.rs:506–536`](https://github.com/Petyok/SSHub/blob/7ffee85/src/app/test_connect.rs#L506-L536), [`src/app/host_form.rs:178–195`](https://github.com/Petyok/SSHub/blob/7ffee85/src/app/host_form.rs#L178-L195).

### OPS-P2-5. The Audit outcome column disappears in a narrow terminal

Fixed-width columns can exhaust the available width before the outcome column. Subtracting two cells from a width of zero or one can also underflow in builds with overflow checks enabled. This is not a claim that a standard release build crashes.

**Suggested fix:** Provide a compact layout that always shows host and status. Check bounds before calculating widths and cover several narrow sizes in render tests.

[`src/tui/screens/audit.rs:22–24`](https://github.com/Petyok/SSHub/blob/7ffee85/src/tui/screens/audit.rs#L22-L24), [`src/tui/screens/audit.rs:303–355`](https://github.com/Petyok/SSHub/blob/7ffee85/src/tui/screens/audit.rs#L303-L355).

### OPS-P2-6. Map can show an ended session as active or connecting

The indicator matches a host name rather than the session’s actual phase, and host details use the first matching object. An older, ended session can mask a newer one.

**Suggested fix:** Match both endpoint and phase. Prefer a ready session and list ended sessions separately.

[`src/tui/screens/map.rs:196–216`](https://github.com/Petyok/SSHub/blob/7ffee85/src/tui/screens/map.rs#L196-L216), [`src/tui/screens/map.rs:2528–2547`](https://github.com/Petyok/SSHub/blob/7ffee85/src/tui/screens/map.rs#L2528-L2547).


## Additional scenarios: stale dialogs, imports, and installation

### EXTRA-P1-1. An initial SFTP connection failure can leave the directory form without its original target

The create-directory form is available while the connection is pending. An initial primary connection failure clears the worker and browser state but leaves the form open; confirming it for the remote pane can then panic. Separately, an idle left pane can revert to the local filesystem after a connection failure, changing the target of an open form. No live operations were performed.

**Suggested fix:** Allow file actions only on a ready endpoint. Bind the form to its original backend and connection generation. If the route changes, dismiss the form with an error and perform no operation. Disconnection must not cause a panic.

[`src/tui/screens/sftp.rs:51–61`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/sftp.rs#L51-L61), [`src/app/sftp.rs:101–118`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L101-L118), [`src/app/sftp.rs:378–414`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L378-L414), [`src/app/sftp.rs:645–678`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L645-L678), [`src/app/sftp.rs:1423–1460`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1423-L1460), [`src/app/sftp.rs:1476–1494`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1476-L1494), [`src/app/sftp.rs:1548–1558`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/sftp.rs#L1548-L1558).

### EXTRA-P2-1. Importing from another client can hide an existing SSH alias

The preview checks for collisions in the launcher DB. The actual host list also includes aliases not yet represented there. A new entry with the same name can hide a previously visible OpenSSH host without changing the original SSH configuration.

**Suggested fix:** Use the combined namespace for both preview and commit. Show same-name, different-endpoint conflicts before writing rather than hiding the existing host.

[`src/cli/inventory.rs:123–144`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/inventory.rs#L123-L144), [`src/import/mod.rs:30–36`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/import/mod.rs#L30-L36), [`src/hosts/loader.rs:19–42`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/hosts/loader.rs#L19-L42).

### EXTRA-P2-2. Refreshing an imported alias can undo concurrent edits to user fields

Sync reads the row in a separate, earlier operation and writes its old notes, tags, and other metadata along with the new configuration. Protection for an existing launcher host and ordinary sequential updates still work; the issue involves two instances.

**Suggested fix:** Update only columns owned by the imported configuration. Do not restore Favorites or other user-managed information from an old snapshot.

[`src/store/hosts.rs:451–491`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/store/hosts.rs#L451-L491), [`src/ssh/import.rs:315–386`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/ssh/import.rs#L315-L386).

### EXTRA-P2-3. The editor can save an unusable `+` key binding

The editor serializes the captured key as `+`, which the parser then treats as a separator. Confirmation does not test whether the binding round-trips. The alternative default, `=`, still works.

**Suggested fix:** Support an unambiguous `Plus` name and the legacy representation. Replace the current binding only if the new value parses back to the original key event.

[`src/keybinds.rs:509–521`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/keybinds.rs#L509-L521), [`src/app/util.rs:766–780`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/util.rs#L766-L780), [`src/app/util.rs:824–863`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/util.rs#L824-L863), [`src/app/keys.rs:1483–1501`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L1483-L1501).

### EXTRA-P2-4. Installing completions should not change Zsh’s default trust checks

If the shell configuration has not already initialized completions, installation generates an initialization block for all completion paths. Its options weaken the normal checks. There is no claim that the user has a directory with unsafe permissions.

**Suggested fix:** Register only SSHub’s completion and keep Zsh’s default checks. Leave existing initialization in place and account for blocks installed by earlier versions.

[`Justfile:85–98`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/Justfile#L85-L98), [Zsh documentation](https://zsh.sourceforge.io/Doc/Release/Completion-System.html#Use-of-compinit).

### EXTRA-P2-5. Overriding directories does not isolate the system keyring

Compatibility mode separates the files and database but retains the legacy installation’s logical keyring namespace. Named profiles are unaffected. This matters particularly for tests that use temporary directories.

**Suggested fix:** Use a fake keyring for tests. If the product needs independent directory overrides, introduce a separate namespace as an explicit mode with a migration path that preserves compatibility.

[`src/profile/mod.rs:238–269`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L238-L269), [`src/profile/mod.rs:382–403`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/profile/mod.rs#L382-L403), [`src/credentials.rs:71–97`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/credentials.rs#L71-L97), [`src/credentials.rs:277–303`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/credentials.rs#L277-L303).

### EXTRA-P2-6. Background OS detection is not tied to the current host revision

The result is tied to an ID, not to the current address revision or icon choice. A late detection result for the same row can overwrite a newer manual choice. Switching profiles replaces the old receiver, so this is not a cross-profile write.

**Suggested fix:** Bind the result to the generation and endpoint, and update the auto-detected field only if it has not changed. Bound the work and cancel it when its owner exits.

[`src/osinfo/detect.rs:22–42`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/osinfo/detect.rs#L22-L42), [`src/osinfo/detect.rs:139–177`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/osinfo/detect.rs#L139-L177), [`src/app/connect.rs:338–355`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/connect.rs#L338-L355).


## Acceptance review: what the user should verify

### ACCEPT-P2-1. Quick Connect can show details for the wrong row or scroll the selection out of view

Quick Connect assumes a fixed number of visible rows when scrolling, even if the terminal renders fewer. For a one-off target, the details pane can also fall back to the last regular result. The action uses the selected index, not the details pane: the risk is that the target shown is not the one activated.

**Recommended change:** Use one viewport calculation and one result model that includes one-off targets. Test the selection in an 80×12 terminal and the details of a one-off target. The current end-to-end test named for connecting checks the argument vector but never sends Enter.

[`src/tui/screens/palette.rs:138–168`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/palette.rs#L138-L168), [`src/tui/screens/palette.rs:248–310`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tui/screens/palette.rs#L248-L310), [`src/app/keys.rs:739–749`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L739-L749), [`tests/e2e/search_and_navigate.rs:78–98`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/tests/e2e/search_and_navigate.rs#L78-L98).

### ACCEPT-P2-2. Recording can stop without warning while a session remains connected

An append or rotation failure disables the transcript writer. Its only diagnostic uses a category that the connected-session filter does not display. The tab can still indicate that recording is on even though the local transcript is no longer being updated.

**Recommended change:** On the affected tab, show a distinct failed or paused state and the reason. Inject a failing writer in a test and verify that the error is reported exactly once and the rest of the session keeps working.

[`src/session/mod.rs:663–675`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L663-L675), [`src/session/mod.rs:1748–1755`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L1748-L1755), [`src/lib.rs:463–470`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/lib.rs#L463-L470).

### ACCEPT-P2-3. Saving an unrelated host field can turn an inherited username into a permanent override

The editor prepopulates the host's editable username from its identity, then saves the value as an explicit override. If the identity or group changes later, the host continues to use the old username.

**Recommended change:** Leave the override empty and display the inherited value separately. Write an override only when the user explicitly changes the username.

[`src/app/host_form.rs:61–68`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/host_form.rs#L61-L68), [`src/app/host_form.rs:207–235`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/host_form.rs#L207-L235), [`src/app/host_form.rs:323–340`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/host_form.rs#L323-L340).

### ACCEPT-P2-4. `import --dry-run` can modify the workspace before the import command handles the request

The preview does not write imported third-party records or their credentials. However, before the import command processes the request, shared CLI initialization creates or migrates the database and resynchronizes known OpenSSH records. This is narrower than the help text's promise not to write anything. The TUI smoke-test environment setting does not disable the headless CLI either: CLI dispatch happens before that check. The documentation should say exactly which operations the dry run covers.

**Recommended change:** Enter preview mode before any initialization that writes to disk, or document the remaining housekeeping writes explicitly.

[`src/cli/help.rs:268–280`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/help.rs#L268-L280), [`src/main.rs:92–97`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/main.rs#L92-L97), [`src/cli/context.rs:33–50`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/context.rs#L33-L50), [`src/hosts/loader.rs:17–35`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/hosts/loader.rs#L17-L35).

### Three UX checks that do not require an SSH connection

1. With many matching results in a short palette, scroll to the selected row. The highlighted result, details pane and mock launcher must all refer to the same ID. Mouse and keyboard should select the same visible row.
2. With one tag already active, filter for another. The active tag should remain visible, the highlight should land on an actual match, and pressing Enter should show hosts matching both tags.
3. In a narrow form, focus a lower field after text above it has wrapped. The field and the Save/Esc controls should remain visible and clickable. Pasting into a toggle must not trigger keyboard shortcuts; pasting into a text field should insert the text exactly once.

Do not credit existing tests with scenarios they never exercise. This branch was not tested against a running TUI, release packages or two concurrent instances.


## Final review: recovery and help-text accuracy

### FIN-P2-1. Forms and sessions handle SSHub settings write failures inconsistently

A PTY session may already have started when an optional `last_connected` write fails; the error can propagate far enough to exit the application. A settings-save error can also be hidden behind a dialog. When the configuration file is malformed, saving a theme can appear to succeed at the TOML write step.

**Recommended change:** A bookkeeping failure should not change the outcome of a connection. A settings error should preserve the draft and the previous file. Apply the same rule to user-created log bookmarks: a bookmark write error must not close the TUI or other sessions. Treat malformed TOML differently from a missing file.

[`src/app/connect.rs:204–218`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/connect.rs#L204-L218), [`src/app/connect.rs:237–254`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/connect.rs#L237-L254), [`src/cli/host.rs:303–323`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/host.rs#L303-L323), [`src/config.rs:438–466`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/config.rs#L438-L466).

### FIN-P2-2. The HostDetail fallback can enter an edit mode with no visible editor

If a legacy alias cannot be materialized as a host record, the code sets an edit mode and initializes a metadata draft, but there is no apparent rendering path for this editor. Enter can apply changes based on the currently selected row. The regular editor and the deletion confirmation use different checks.

**Recommended change:** On failure, show a clear error or open the normal visible form bound to a specific host ID. A hidden mode should never write to whichever row the cursor currently selects.

[`src/app/host_crud.rs:16–39`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/host_crud.rs#L16-L39), [`src/app/host_detail.rs:4–29`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/host_detail.rs#L4-L29), [`src/app/host_detail.rs:46–76`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/host_detail.rs#L46-L76), [`src/app/keys.rs:881–917`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/keys.rs#L881-L917).

### FIN-P2-3. Shrinking a split terminal can leave keyboard focus in an invisible pane

Focus cycles through all leaves in the pane tree, including panes that have no rows left to display. The PTY receives a minimum virtual size, but keystrokes still go to the selected session even when none of its contents are visible. This is distinct from mouse targeting getting out of sync between events.

**Recommended change:** Route input only to visible panes. Preserve the last actual PTY size and let users switch to or enlarge a hidden pane without silently forwarding keystrokes to it.

[`src/app/panes.rs:188–209`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/panes.rs#L188-L209), [`src/app/panes.rs:438–455`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/panes.rs#L438-L455), [`src/app/session.rs:121–156`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/app/session.rs#L121-L156).

### FIN-P2-4. An open transcript can omit the final output after the process exits

A child process exiting does not close the buffered transcript writer held by the session. The tab stays visible and read-only, but the viewer reads the on-disk file rather than the session's remaining buffer.

**Recommended change:** Once all final output has been received, close the segment or explicitly flush it and check the result. Report the cause if the operation fails.

[`src/session_log.rs:156–165`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session_log.rs#L156-L165), [`src/session_log.rs:210–248`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session_log.rs#L210-L248), [`src/session/mod.rs:767–782`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L767-L782), [`src/session/mod.rs:1615–1621`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/session/mod.rs#L1615-L1621), [`src/log_browser.rs:113–118`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/log_browser.rs#L113-L118).

### FIN-P2-5. The timeout help promises to stop the remote command, which the CLI cannot guarantee

The timeout mechanism terminates the local process, its process group, or both. The client itself acknowledges that remote work may continue after a disconnect, but the manual describes exit code 124 as meaning the remote command stopped.

**Recommended change:** Document 124 as the end of the local client's wait, with the remote outcome unknown. Do not present it as evidence that automatically retrying the operation is safe.

[`man/sshub.1:460–472`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/man/sshub.1#L460-L472), [`src/cli/help.rs:92–96`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/help.rs#L92-L96), [`src/cli/exec.rs:227–234`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L227-L234), [`src/cli/exec.rs:370–384`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/exec.rs#L370-L384).

### FIN-P2-6. The documented keep-alive example does not enable reconnection

The example creates a tunnel without enabling reconnection. Running it in the foreground does not by itself change the saved `auto_connect` setting. If the connection drops, the process may exit normally instead of reconnecting.

**Recommended change:** Make the example and help text agree with the explicit option. Keep foreground operation without retries available to users who choose it.

[`README.md:317–322`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/README.md#L317-L322), [`src/cli/tunnel.rs:148–197`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/tunnel.rs#L148-L197), [`src/cli/tunnel.rs:308–321`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/cli/tunnel.rs#L308-L321), [`src/tunnel/mod.rs:344–351`](https://github.com/Petyok/SSHub/blob/7ffee857d8e759cde28cbce69900a91995b63a90/src/tunnel/mod.rs#L344-L351).

For future PRs, test release packages themselves; a locally built development binary is not a substitute. Isolate the system credential store and network as well as filesystem paths in smoke tests. Auto-quit still runs initialization, and disabling update checks does not disable all background probes. Set current `SSHUB_*` variables separately from legacy ones, and capture probe state in test backends.


## Acceptance criteria for the first fixes

Use mock handlers, a typed in-memory filesystem and a temporary inventory. These are requirements for future tests, not results from a test run.

| Scenario | Expected behavior after the fix |
| --- | --- |
| Host selection / SFTP from the active tab | The launcher receives the ID shown to the user or is not called. It never silently reuses a different session. Retain the fast path when the endpoint matches. |
| Initial SFTP connection fails | Invalidate only that connection's dialog. Do not redirect its action to the local backend or another endpoint. Independent forms and open sessions remain intact. |
| SFTP overwrite | The expected new contents retain the prior permitted mode. A failure before replacement leaves the original bytes and permissions intact. If the outcome is unknown, do not discard a potentially recoverable copy or report completion. |
| SFTP queue and cancellation | A draft can be removed; cancellation of an in-flight operation must be confirmed by its own worker. A late acknowledgement does not touch the next queue, and completed work is not reported as canceled. |
| File-tree boundaries | If the object type is unconfirmed, the mock backend receives no requests to traverse or write outside the confirmed boundary. Test an ordinary tree and a partial failure separately; do not promise automatic rollback of completed operations. |
| Import and transfer | Skipping an item changes neither the database nor credentials. A changed ID or version invalidates the plan. If the source no longer matches or the destination write fails, preserve the original and report the precise reason. |
| Profile reset and selection | Keep storage generations distinct. Reopening a name must not mix data from different profiles. A cleanup failure must not be reported as a completed reset. |
| Form error | Keep the entered values in the form and display the error there. Other terminals stay open. The successful path remains just as quick. |
