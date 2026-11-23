#!/bin/sh
# timeout: 3000
# 105 [G]: what a connection may ask the Hub for (design 6, plan 3.10 grammar, 3.14 item 8.1), driven against the real Hub image. The
# forced command of a member key is `sshub team-serve --device <hex16>` and sees `SSH_ORIGINAL_COMMAND`; this scenario runs that entry
# on the Hub itself with the variable set, which is exactly what sshd does, so every refusal is the Hub's own. (1) A member of main asks
# for the space ops it is not in: refused, nothing opened, no database created. (2) The grammar: `sync <not 16 hex>`, a path, `join` under
# --device, `sync` under --invite, extra words, empty: all refused. (3) The rendered keys: every line matches exactly one template and
# the unix account is the one account `hub`.
# (4) Removal while a slow round is open (hook SSHUB_E2E_RENDER_DELAY_MS, written to <profile root>/team-hub/e2e-hooks.env, plan 3.15 item 11): the
# rendered keys are never seen half-written while the removal waits to render, and end without the removed member's line and with its goodbye line.
# (5) A crash between the commit and the render (SSHUB_E2E_CRASH_AFTER_COMMIT=render): the cut is stored, the removed member's key line is still
# there (stale), and the next ordinary round of anybody renders it away (render on every start).
# Not driven here (they are Hub unit tests, plan H1): a Hello without `domain` (`round_team_hello_missing_domain_refused`), a device id that
# differs from the key's line (`hub_membership_check`).
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=105-team-selector
team_require "$NAME"
# the Hub's own event log (e2e-hooks builds): rounds, renders, the crash hook
hub_events() { echo "--- Hub e2e-events.log ($1)"; hubsh 'cat "$HOME/.local/share/sshub/team-hub/e2e-events.log" 2>/dev/null || echo "(no events file)"' | sed 's/^/    | /'; }

reset_team
hub_init
team_create team-a acme
showj "team-a creates the space ops" tp team-a team space create ops --json
OPS_ID=$(pf "$LAST_OUT" space)
team_invite team-a bea writer --space main
team_join team-b "$LINK" team-a bea
tspread team-a team-b team-a
BDEV=$(member_dev team-a bea)
RK='$HOME/.local/share/sshub/team-hub/authorized_keys.rendered'
serve() { hubsh "SSH_ORIGINAL_COMMAND='$1' sshub team-serve $2 </dev/null"; }

echo "--- (1) a member of main asks for ops"
show "device b asks for the space ops" serve "sync $OPS_ID" "--device $BDEV"
check "refused (exit non-zero)" "[ '$LAST_RC' -ne 0 ]"
check "no frame is served" "[ -z \"\$(printf '%s' \"\$LAST_OUT\" | grep -a 'U1dSM' )\" ]"
show "device b asks for its own space main (control)" serve "sync $SPACE_ID" "--device $BDEV"
check "the allowed domain is not refused for membership (it just has no peer on stdin)" "! printf '%s' \"\$LAST_OUT\" | grep -qi 'not a member'"

echo "--- (2) the grammar"
for cmd in "sync zzzzzzzzzzzzzzzz" "sync ../../etc/passwd" "sync $SPACE_ID extra" "sync" "" "join $SPACE_ID" "SYNC $SPACE_ID" "sync 0123456789abcde" "sync 0123456789abcdef0"; do
  show "device b with '$cmd'" serve "$cmd" "--device $BDEV"
  check "'$cmd' is refused" "[ '$LAST_RC' -ne 0 ]"
done
show "an invite entry with a sync request" serve "sync $SPACE_ID" "--invite 0123456789abcdef"
check "--invite accepts only join" "[ '$LAST_RC' -ne 0 ]"
for id in "0123456789ABCDEF" "0123456789abcde" "../../../tmp" "0123456789abcdef; id"; do
  show "device id '$id'" serve "sync $SPACE_ID" "--device '$id'"
  check "device id '$id' is not 16 lowercase hex: refused" "[ '$LAST_RC' -ne 0 ]"
done
check "nothing was created for a refused request" "[ \"\$(hubsh 'ls \"\$HOME/.local/share/sshub/teams\" | wc -l')\" = 1 ]"

echo "--- (3) the rendered keys and the account"
LINES=$(hubsh "wc -l < \"$RK\"")
OK=$(hubsh "grep -E -c '^restrict,command=\"sshub team-serve --device [0-9a-f]{16}\" ssh-ed25519 [A-Za-z0-9+/]{68}\$|^restrict,command=\"sshub team-serve --invite [0-9a-f]{16}\" ssh-ed25519 [A-Za-z0-9+/]{68}\$|^restrict,command=\"sshub team-goodbye --device [0-9a-f]{16}\" ssh-ed25519 [A-Za-z0-9+/]{68}\$|^restrict,command=\"sshub team-claim-serve( --restore)?\" ssh-ed25519 [A-Za-z0-9+/]{68}\$' \"$RK\"")
echo "rendered lines $LINES, matching a template $OK"
check "every rendered line matches exactly one template" "[ '$LINES' -ge 1 ] && [ '$LINES' = '$OK' ]"
CMDS=$(hubsh "grep -c '^restrict,command=' \"$RK\"")
check "no line grants a shell or forwarding (every line starts with restrict, and carries a command)" "[ '$CMDS' = '$LINES' ]"
ACCTS=$($C exec -T team-hub sh -c "awk -F: '\$3 >= 1000 && \$3 < 65000 {print \$1}' /etc/passwd | tr '\n' ' '")
check "the container has one login account: hub" "[ '$ACCTS' = 'hub ' ]"
check "sshd allows only hub" "$C exec -T team-hub sh -c 'grep -q \"^AllowUsers hub\" /etc/ssh/sshd_config'"
check "password and shell logins are off" "$C exec -T team-hub sh -c 'grep -q \"^PasswordAuthentication no\" /etc/ssh/sshd_config && grep -q \"^AuthenticationMethods publickey\" /etc/ssh/sshd_config'"

echo "--- (4) removal while a slow round is open"
team_invite team-a cy writer --space main
team_join team-c "$LINK" team-a cy
tspread team-a team-b team-c team-a
CMEM=$(member_id team-a cy); CDEV=$(member_dev team-a cy)
LINE_RE='^restrict,command="sshub team-[a-z-]+( --[a-z]+)?( [0-9a-f]{16})?" ssh-ed25519 [A-Za-z0-9+/]{68}$'
check "c's member line is in the rendered keys" "[ \"\$(hubsh 'grep -c \"team-serve --device $CDEV\" \"$RK\"')\" = 1 ]"
check "the Hub is told to delay the render by 8 seconds" "hub_hooks SSHUB_E2E_RENDER_DELAY_MS=8000"
$C exec -T -u hub team-hub sh -c 'f="$HOME/.local/share/sshub/team-hub/authorized_keys.rendered"; i=0; bad=0; while [ $i -lt 60 ]; do n=$(wc -l < "$f"); ok=$(grep -Ec "$1" "$f"); [ "$n" = "$ok" ] || bad=$((bad + 1)); i=$((i + 1)); sleep 0.5; done; echo "bad=$bad"' sh "$LINE_RE" > /tmp/e2e-watch.out 2>&1 &
WP=$!
showj "team-a removes c while the Hub renders slowly" tp team-a team remove "$CMEM" --yes --json
echo "delivered (slow render part): $(printf '%s' "$LAST_OUT" | pjq -r '.delivered // "n/a"')"
check "the removal is signed" "[ '$LAST_RC' -eq 0 ]"
tsync team-b
wait $WP
echo "watcher: $(cat /tmp/e2e-watch.out)"
check "the rendered keys were never half-written (every read held only valid lines)" "grep -q '^bad=0\$' /tmp/e2e-watch.out"
check "c's member line is gone" "[ \"\$(hubsh 'grep -c \"team-serve --device $CDEV\" \"$RK\" || true')\" = 0 ]"
check "c's goodbye line is there" "[ \"\$(hubsh 'grep -c \"team-goodbye --device $CDEV\" \"$RK\"')\" = 1 ]"
hub_events "after the slow removal"
hub_hooks_clear
tsync team-a
tsync team-c
show "team-c team status" tp team-c team status --json
expect "c is refused after the slow removal" "$LAST_OUT" '.verdict == "removed"'

echo "--- (5) a crash between the commit and the render"
team_invite team-a dee writer --space main
team_join team-d "$LINK" team-a dee
tspread team-a team-b team-d team-a
DMEM=$(member_id team-a dee); DDEV=$(member_dev team-a dee)
check "d's member line is in the rendered keys" "[ \"\$(hubsh 'grep -c \"team-serve --device $DDEV\" \"$RK\"')\" = 1 ]"
check "the Hub is told to crash after the commit, before the render" "hub_hooks SSHUB_E2E_CRASH_AFTER_COMMIT=render"
showj "team-a removes d (the Hub process dies after storing the cut)" tp team-a team remove "$DMEM" --yes --json
echo "delivered (crash part): $(printf '%s' "$LAST_OUT" | pjq -r '.delivered // "n/a"')"
echo "(the verb may report the interrupted round; what counts is the Hub's state below)"
check "the cut is stored on the Hub" "[ \"\$(hsq roster \"SELECT count(*) FROM sync_ops WHERE kind='MemberRemove' AND state='applied'\")\" -ge 2 ]"
# every Hub command renders at its start (events: `start render`), so the window of stale keys after the crash is closed by the next round of the same
# `team remove` (a's other domains); it is logged, not asserted: the hook line and the following `start render` are in the event log below
echo "d's member line right after the crash: $(hubsh 'grep -c "team-serve --device '"$DDEV"'" "'"$RK"'" || true') (informational)"
hub_events "after the crash"
hub_hooks_clear
tsync team-a
tsync team-b
check "the next ordinary round renders it away: d's member line is gone" "[ \"\$(hubsh 'grep -c \"team-serve --device $DDEV\" \"$RK\" || true')\" = 0 ]"
check "d's goodbye line is there" "[ \"\$(hubsh 'grep -c \"team-goodbye --device $DDEV\" \"$RK\"')\" = 1 ]"
tsync team-d
show "team-d team status" tp team-d team status --json
expect "d is refused" "$LAST_OUT" '.verdict == "removed"'

echo "--- a removal without any hook is delivered"
BMEM=$(member_id team-a bea)
showj "team-a removes b with no hook" tp team-a team remove "$BMEM" --yes --json
check "the Hub took the removal (delivered is true)" "printf '%s' '$LAST_OUT' | pjq -e '.delivered == true' >/dev/null"
hub_events "end of the scenario"

team_view
finish "$NAME"
