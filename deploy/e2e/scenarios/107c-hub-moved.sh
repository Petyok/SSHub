#!/bin/sh
# timeout: 3000
# 107c [G]: the Hub moves (design 6, plan 3.10/3.14). a owns acme on team-hub; b is a writer. A new Hub (team-hub2, `team-hub init --restore
# --address`) prints a restore claim; a runs `team hub-rekey --claim` (one signed HubKey per domain, resumable, reported as n of n domains
# done). The OLD Hub is still alive: b's next round reads the admin-signed HubKey from the roster, verified from the pinned genesis, and
# follows to team-hub2 with no words and no question. Then the old Hub is stopped: a new host published by a reaches b through the new Hub
# only. Not driven here (forged ops): a HubKey forged by a cut admin, a half-restored Hub (108).
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=107c-hub-moved
team_require "$NAME"

reset_team
hub_init
team_create team-a acme
team_invite team-a bea writer --space main
team_join team-b "$LINK" team-a bea
add_host team-a before-move
check "a publishes before-move" "tp team-a team publish before-move --space main"
tspread team-a team-b team-a
check "b has before-move" "tp team-b host list 2>&1 | grep -q before-move"
show "b's hub address" tp team-b team list --json
expect "b talks to team-hub:2222" "$LAST_OUT" '.[0].hub == "team-hub:2222"'

echo "--- the new Hub is prepared and a re-keys every domain"
hub_init team-hub2 team-hub2:2222 restore
CLAIM2=$CLAIM
showj "team-a team hub-rekey" tp team-a team hub-rekey --claim "$CLAIM2" --json
check "every domain is done" "[ '$LAST_RC' -eq 0 ] && printf '%s' '$LAST_OUT' | pjq -e '(.domains | length) >= 2 and all(.domains[]; .done == true)' >/dev/null"
tspread team-a team-b

echo "--- b follows the signed HubKey with no words and no question (the old Hub is still up)"
show "b's team list" tp team-b team list --json
expect "b now talks to team-hub2:2222" "$LAST_OUT" '.[0].hub == "team-hub2:2222"'
show "b's status" tp team-b team status --json
expect "b is up to date through the new Hub" "$LAST_OUT" '.verdict == "up_to_date"'
check "b was never asked for words (the status text has none)" "! tp team-b team status 2>&1 | grep -qi words"

echo "--- the old Hub is stopped"
check "the old Hub stops" "$C stop team-hub >/dev/null 2>&1"
add_host team-a after-move
check "a publishes after-move" "tp team-a team publish after-move --space main"
tspread team-a team-b team-a
check "b has after-move, through the new Hub only" "tp team-b host list 2>&1 | grep -q after-move"
show "a's status" tp team-a team status --json
expect "a is up to date" "$LAST_OUT" '.verdict == "up_to_date"'
check "the new Hub holds the roster and the space" "[ \"\$(hub2sh 'ls \"\$HOME/.local/share/sshub/teams\"/*/ | grep -c \"\\.db\"')\" -ge 2 ]"

team_view
finish "$NAME"
