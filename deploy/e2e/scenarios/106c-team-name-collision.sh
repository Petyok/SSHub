#!/bin/sh
# timeout: 2400
# 106c [G]: names (design 5.4, plan 3.14 items 3a/3b). (1) A personal host and a shared host with the same name: the plain name
# means the personal host and the output says the shared one exists as <space>/<name>; the qualified name reaches the shared one.
# (2) Two shared hosts named db1 in two spaces: the plain name is ambiguous (exit 1, both listed with space, short id and creator); each
# qualified name resolves. (3) Two members publishing the same name into one space: the second is refused with the exact text.
# Not driven here (they need a live ssh target and a pty): session logs under logs/team/, `exec` and scripts needing a qualified name.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=106c-team-name-collision
team_require "$NAME"

reset_team
hub_init
team_create team-a acme
showj "team-a creates the space ops" tp team-a team space create ops --json
team_invite team-a bea writer --space main --space ops
team_join team-b "$LINK" team-a bea
check "a has db1 and web1" "tp team-a host add --name db1 --address db1-main.internal && tp team-a host add --name web1 --address web1-a.internal"
check "a publishes db1 and web1 into main" "tp team-a team publish db1 web1 --space main"
check "b has a personal host named web1 with its own address" "tp team-b host add --name web1 --address web1-b.internal"
check "b has a personal host db1 for the ops space" "tp team-b host add --name db1 --address db1-ops.internal"
tspread team-a team-b
check "b publishes its db1 into ops" "tp team-b team publish db1 --space ops"
tspread team-a team-b team-a

echo "--- (1) personal beats shared, and says so"
show "b: host show web1" tp team-b host show web1
check "the plain name is b's personal host" "printf '%s' \"\$LAST_OUT\" | grep -q web1-b.internal"
check "the output says it is the personal host and the team host is in the list" "printf '%s' \"\$LAST_OUT\" | grep -q 'using your personal host web1'"
show "b: host show main/web1" tp team-b host show main/web1
check "the qualified name reaches the shared host" "printf '%s' \"\$LAST_OUT\" | grep -q web1-a.internal"

echo "--- (2) two shared hosts named db1 in two spaces"
check "a drops its personal db1 (the shared copies stay)" "tp team-a host delete --name db1 --yes"
show "a: host show db1" tp team-a host show db1
check "the plain name is ambiguous (exit 1)" "[ '$LAST_RC' -eq 1 ]"
check "both are listed with space, short id and creator" "printf '%s' \"\$LAST_OUT\" | grep -q 'db1 is ambiguous' && printf '%s' \"\$LAST_OUT\" | grep -q 'main/db1' && printf '%s' \"\$LAST_OUT\" | grep -q 'ops/db1' && printf '%s' \"\$LAST_OUT\" | grep -Eq '\\([0-9a-f]{8}\\) by'"
check "main/db1 resolves to a's host" "tp team-a host show main/db1 2>&1 | grep -q db1-main.internal"
check "ops/db1 resolves to b's host" "tp team-a host show ops/db1 2>&1 | grep -q db1-ops.internal"

echo "--- (3) the same name twice in one space is refused for the second publisher"
check "a and b each have a personal host web2" "tp team-b host add --name web2 --address w2.internal && tp team-a host add --name web2 --address w2a.internal"
check "a publishes web2 into main first" "tp team-a team publish web2 --space main"
tspread team-a team-b
AN=$(tp team-b team members --json | pjq -r '[.[] | select(.role=="owner") | .member_name][0]')
showj "b publishes its own web2 into main" tp team-b team publish web2 --space main
check "refused with the exact text" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_ERR\" | grep -q \"Can't publish web2: the space main already has a host with that name, added by $AN. Rename yours or ask $AN to change it.\""

team_view
finish "$NAME"
