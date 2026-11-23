#!/bin/sh
# timeout: 3000
# 106d [G]: what applies at once and what waits (design 5.2, plan 3.3 tiers). a publishes; b receives. Tier A (a new host, a label, an
# address) applies at once. Tier B (remote_command, forward_agent, environment, an unknown proxy hop) is held on b, GROUPED BY VALUE: four
# hosts with the same remote command are one group of four; approving the group applies all four, and a later host with the same approved
# value applies at once. The same for a hop: approving the hop `jumpA` applies every host that uses it and later hosts at once. The author's
# own device is never asked. Not driven here (Stage 2): a changed address on a credentialed host and a re-sealed password.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=106d-team-tiers
team_require "$NAME"

group_of() { printf '%s' "$1" | pjq -r --arg w "$2" '[.[] | select(.summary | test($w; "i")) | .group][0] // empty'; }

reset_team
hub_init
team_create team-a acme
team_invite team-a bea writer --space main
team_join team-b "$LINK" team-a bea
tspread team-a team-b

echo "--- tier A applies at once"
for n in plain1 plain2; do add_host team-a $n; done
check "a publishes two plain hosts" "tp team-a team publish plain1 plain2 --space main"
tspread team-a team-b
check "b has both at once" "tp team-b host list 2>&1 | grep -q plain1 && tp team-b host list 2>&1 | grep -q plain2"
show "b's queue" tp team-b team review --json
expect "nothing is held" "$LAST_OUT" 'length == 0'

echo "--- tier B is grouped by value"
for n in rc1 rc2 rc3 rc4; do add_host team-a $n; done
check "a gives four hosts the same remote command" "for n in rc1 rc2 rc3 rc4; do tp team-a host edit --name \$n --set-remote-command 'tmux attach' || exit 1; done"
check "a publishes them" "tp team-a team publish rc1 rc2 rc3 rc4 --space main"
tspread team-a team-b
show "b's queue" tp team-b team review --json
expect "one group of four about the remote command" "$LAST_OUT" 'length == 1 and .[0].count == 4 and (.[0].summary | test("remote"; "i"))'
G=$(group_of "$LAST_OUT" remote)
check "none of the four runs the command on b yet" "! tp team-b host show main/rc2 --format json 2>&1 | grep -q 'tmux attach'"
check "the author's device is not asked" "[ \"\$(tp team-a team review --json | pjq length)\" = 0 ]"
show "b approves the group" tp team-b team review --approve "$G"
check "the approval worked" "[ '$LAST_RC' -eq 0 ]"
check "all four apply" "for n in rc1 rc2 rc3 rc4; do tp team-b host show main/\$n --format json 2>&1 | grep -q 'tmux attach' || exit 1; done"
check "a later host with the same remote command is held again (remote_command is per host, design: only approved hops apply at once)" "tp team-a host add --name rc5 --address rc5.internal && tp team-a host edit --name rc5 --set-remote-command 'tmux attach' && tp team-a team publish rc5 --space main && tspread team-a team-b && ! tp team-b host show main/rc5 --format json 2>&1 | grep -q 'tmux attach'"

echo "--- forward_agent, environment and an unknown hop are held too"
check "a makes three more kinds of change" "tp team-a host add --name fa1 --address fa1.internal && tp team-a host edit --name fa1 --set-forward-agent && tp team-a host add --name env1 --address env1.internal && tp team-a host edit --name env1 --set-environment 'FOO=bar' && tp team-a host add --name hop1 --address hop1.internal && tp team-a host edit --name hop1 --set-proxy-jump jumpA"
check "a publishes them" "tp team-a team publish fa1 env1 hop1 --space main"
tspread team-a team-b
show "b's queue" tp team-b team review --json
expect "four groups: rc5 held again, forward_agent, environment and the hop" "$LAST_OUT" 'length == 4'
check "b's own list still shows the three hosts (the held fields are not applied)" "tp team-b host list 2>&1 | grep -q hop1"
HG=$(group_of "$LAST_OUT" "jumpA|hop")
check "a group names the hop" "[ -n '$HG' ]"

echo "--- approving a hop applies every host that uses it and later hosts at once"
check "a adds five more hosts through the same hop" "for n in 1 2 3 4 5; do tp team-a host add --name viaA\$n --address via\$n.internal && tp team-a host edit --name viaA\$n --set-proxy-jump jumpA || exit 1; done && tp team-a team publish viaA1 viaA2 viaA3 viaA4 viaA5 --space main"
tspread team-a team-b
show "b's queue" tp team-b team review --json
HG=$(group_of "$LAST_OUT" "jumpA")
echo "the hop group: $HG"
show "b approves the hop" tp team-b team review --approve "$HG"
check "approved" "[ '$LAST_RC' -eq 0 ]"
check "all hosts using jumpA apply on b" "for n in hop1 viaA1 viaA2 viaA3 viaA4 viaA5; do tp team-b host show main/\$n 2>&1 | grep -q jumpA || exit 1; done"
check "a later host through the same hop applies at once" "tp team-a host add --name viaA6 --address via6.internal && tp team-a host edit --name viaA6 --set-proxy-jump jumpA && tp team-a team publish viaA6 --space main && tspread team-a team-b && tp team-b host show main/viaA6 2>&1 | grep -q jumpA"

echo "--- share-net on a team server asks every run (on a terminal) and is refused without one"
show "b connects to a team host with --share-net and no tty" tp team-b connect main/plain1 --share-net
check "refused without a terminal (the text names the network share)" "[ '$LAST_RC' -ne 0 ] && printf '%s' \"\$LAST_OUT\" | grep -qi 'network'"
check "on a pty the question is shown (answer n, nothing connects)" "tty_answer team-b 'connect main/plain1 --share-net' n 'network' | grep -qi 'network'"

team_view
finish "$NAME"
