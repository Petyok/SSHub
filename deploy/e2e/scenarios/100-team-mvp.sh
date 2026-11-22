#!/bin/sh
# timeout: 2400
# 100 [G]: Team Hub MVP (Stage 1 gate, plan 4.2). a creates the team "acme" with its first space "main" on the real Hub image
# and publishes three hosts; b joins into main; c joins into a second space "ops" and is not in main. A safe edit and an
# `address` edit reach b at once; a `remote_command` edit is held on b until b approves it (the author's own device and a device
# outside the space are not asked). Nothing here uses credentials (a Stage 1 space is hosts only).
# A shared host is edited by changing the personal copy and running `team publish` again (an upsert, 3.14 item 3a); `host show
# <space>/<name>` reads it by its qualified name (3.14 item 3b).
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=100-team-mvp
team_require "$NAME"

reset_team
hub_init
team_create team-a acme
check "team-a has the team and the space main" "tp team-a team list | grep -q acme"
for h in web1 db1 api1; do add_host team-a $h; done
show "team-a publishes three hosts into main" tp team-a team publish web1 db1 api1 --space main --json
check "three hosts were published" "[ \"\$(printf '%s' '$LAST_OUT' | pjq '.published | length')\" = 3 ]"
check "the Hub took the publish (delivered is true)" "printf '%s' '$LAST_OUT' | pjq -e '.delivered == true' >/dev/null"

team_invite team-a bea writer --space main
team_join team-b "$LINK" team-a bea
show "team-a creates the second space ops" tp team-a team space create ops --json
OPS_ID=$(pf "$LAST_OUT" space)
check "the space ops exists" "[ '$LAST_RC' -eq 0 ] && [ -n '$OPS_ID' ]"
team_invite team-a cy writer --space ops
team_join team-c "$LINK" team-a cy

tspread team-a team-b team-c team-a
check "b sees the three hosts of main" "[ \"\$(space_hosts team-b main)\" = 3 ]"
check "c sees no host of main (it is not in the space)" "! tp team-c host list 2>&1 | grep -q -e web1 -e db1 -e api1"
st=$(tp team-c team status --json 2>/dev/null || true)
expect "c has the space ops and not main" "$st" '[.team.spaces[].name] == ["ops"]'

echo "--- a safe edit and an address edit apply at once on b"
check "a labels web1 (safe)" "tp team-a host edit --name web1 --set-label lab-100"
check "a changes the address of db1" "tp team-a host edit --name db1 --set-address db1.moved.internal"
check "a publishes both changes" "tp team-a team publish web1 db1 --space main"
tspread team-a team-b team-a
check "b shows the label at once" "tp team-b host show main/web1 2>&1 | grep -q lab-100"
show "b reads web1 as json" tp team-b host show main/web1 --format json
expect "the shared host says which space and who added it" "$LAST_OUT" '.team.space_name == "main" and (.team.added_by | length) > 0 and (.team.uid | length) == 32'
check "shared host show never prints a secret" "! printf '%s' \"\$LAST_OUT\" | grep -qiE '\"(password|passphrase|secret)\":'"
check "b shows the new address at once" "tp team-b host show main/db1 2>&1 | grep -q db1.moved.internal"
show "b's review queue is empty after the safe changes" tp team-b team review --json
expect "nothing is held on b" "$LAST_OUT" 'length == 0'

echo "--- a remote_command edit waits on the devices that have not approved it"
check "a sets a remote_command on api1" "tp team-a host edit --name api1 --set-remote-command 'uptime'"
check "a publishes it" "tp team-a team publish api1 --space main"
tspread team-a team-b team-a
show "a shows api1" tp team-a host show main/api1 --format json
check "a (the author) shows it applied" "printf '%s' \"\$LAST_OUT\" | grep -q 'remote_command.*uptime'"
show "b holds it for review" tp team-b team review --json
expect "b has one group about api1's remote command" "$LAST_OUT" 'length == 1 and (.[0].count >= 1) and (.[0].summary | test("remote"; "i"))'
check "b does not show it before approving" "! tp team-b host show main/api1 --format json 2>&1 | grep -q 'remote_command.*uptime'"
G=$(pf "$(printf '%s' "$LAST_OUT" | pjq -c '.[0]')" group)
show "b approves the group" tp team-b team review --approve "$G"
check "the approval worked" "[ '$LAST_RC' -eq 0 ]"
check "b now shows the remote command" "tp team-b host show main/api1 --format json | grep -q 'remote_command.*uptime'"
show "c's review queue stays empty" tp team-c team review --json
expect "nothing is held on c" "$LAST_OUT" 'length == 0'

team_view
finish "$NAME"
