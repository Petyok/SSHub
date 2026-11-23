#!/bin/sh
# timeout: 1800
# 103i: a removed member's next login meets the goodbye door and nothing else (design 4.4, plan 4.2). From the member's side: the
# status verdict says who removed it and when and names the one command, no later change of the space reaches it, and
# `team forget` deletes the local shared data (shared hosts leave `host list`, the team leaves `team list`, no team database
# stays, the personal hosts stay).
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=103i-team-goodbye
team_require "$NAME"

reset_team
hub_init
team_create team-a acme
add_host team-a shared1
check "team-a publishes shared1" "tp team-a team publish shared1 --space main"
team_invite team-a bea writer --space main
team_join team-b "$LINK" team-a bea
add_host team-b mine1
tspread team-a team-b team-a
check "b sees the shared host" "tp team-b host list 2>&1 | grep -q shared1"
BMEM=$(member_id team-a bea)
show "team-a removes b" tp team-a team remove "$BMEM" --yes
check "the removal is signed" "[ '$LAST_RC' -eq 0 ]"
tspread team-a

echo "--- b's next login meets the goodbye door"
tsync team-b
show "team-b team status (text)" tp team-b team status
check "it says who removed b" "printf '%s' \"\$LAST_OUT\" | grep -q 'removed from acme by'"
check "it carries a date" "printf '%s' \"\$LAST_OUT\" | grep -Eq '20[0-9]{2}-[0-9]{2}-[0-9]{2}'"
check "it gives the one command" "printf '%s' \"\$LAST_OUT\" | grep -q 'sshub team forget'"
show "team-b team status (json)" tp team-b team status --json
expect "the verdict is removed and no team is shown" "$LAST_OUT" '.verdict == "removed" and .team == null'
check "a changes shared1 after the removal" "tp team-a host edit --name shared1 --set-label after-removal && tp team-a team publish shared1 --space main"
tsync team-a; tsync team-b
check "b gets no new shared change after the removal" "! tp team-b host show acme/shared1 2>&1 | grep -q after-removal && ! tp team-b host show main/shared1 2>&1 | grep -q after-removal"

echo "--- team forget deletes the local shared data"
TID=$(tp team-b team list --json 2>/dev/null | pjq -r '.[0].team // empty')
check "b still lists the team until it forgets it" "[ -n '$TID' ]"
show "team-b team forget" tp team-b team forget "$TID"
check "forget succeeds" "[ '$LAST_RC' -eq 0 ]"
check "the shared host is gone from b's list" "! tp team-b host list 2>&1 | grep -q shared1"
check "b's personal host stays" "tp team-b host list 2>&1 | grep -q mine1"
check "no team database is left on b" "[ \"\$(tsh team-b 'find \"\$HOME/.local/share/sshub\" -path \"*/teams/*\" -name \"*.db\" 2>/dev/null | wc -l')\" = 0 ]"
show "team-b team list" tp team-b team list --json
expect "b has no team" "$LAST_OUT" 'length == 0'

team_view
finish "$NAME"
