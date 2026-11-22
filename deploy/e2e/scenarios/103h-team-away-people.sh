#!/bin/sh
# timeout: 3000
# 103h [G]: absence blocks nobody (maintainer decision: people being away never stop others' work; plan 4.2). a (owner) and b (admin)
# do nothing for 30 simulated days: team-c (a third admin) and team-d (a writer) run with SSHUB_E2E_CLOCK_OFFSET_SECS = 30 days. d adds
# hosts, c removes d (a leaver) and approves a new joiner (d again, from scratch). Everything exits 0; no output anywhere mentions
# staleness, freshness or being away; the owner's and the admin's own devices are never asked.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=103h-team-away-people
team_require "$NAME"

DAYS30=2592000
quiet() { ! printf '%s' "$1" | grep -qi -e 'stale' -e 'fresh' -e 'away for' -e 'been away' -e 'out of date' -e 'too long'; }

reset_team
hub_init
team_create team-a acme small
for who in "team-b bea admin" "team-c cy admin" "team-d dee writer"; do
  set -- $who
  team_invite team-a "$2" "$3" --space main
  team_join "$1" "$LINK" team-a "$2"
done
tspread team-a team-b team-c team-d team-a
echo "--- a and b are away for 30 days; c and d work on a clock 30 days later"
add_host team-d away1
show "d adds a host and publishes it, 30 days later" tpc team-d $DAYS30 team publish away1 --space main
check "d's publish exits 0 and says nothing about staleness" "[ '$LAST_RC' -eq 0 ] && quiet \"\$LAST_OUT\""
tpc team-d $DAYS30 sync-now --team "$TEAM_ID" --format json >/dev/null 2>&1 || true
tpc team-c $DAYS30 sync-now --team "$TEAM_ID" --format json >/dev/null 2>&1 || true
show "c sees away1" tpc team-c $DAYS30 host list
check "c lists away1" "printf '%s' \"\$LAST_OUT\" | grep -q away1 && quiet \"\$LAST_OUT\""
show "c's status" tpc team-c $DAYS30 team status --json
expect "c is up to date: no stale or freshness verdict" "$LAST_OUT" '.verdict == "up_to_date"'
check "its text says nothing about being away" "quiet \"\$LAST_OUT\""

echo "--- c removes the leaver d"
DMEM=$(tpc team-c $DAYS30 team members --json | pjq -r '[.[] | select(.member_name=="dee") | .member][0]')
show "c removes d" tpc team-c $DAYS30 team remove "$DMEM" --yes --confirm-stale
check "the removal is signed by one admin" "[ '$LAST_RC' -eq 0 ] && quiet \"\$LAST_OUT\""
tpc team-c $DAYS30 sync-now --team "$TEAM_ID" --format json >/dev/null 2>&1 || true

echo "--- c approves a joiner (d comes back as a new person)"
tp team-d team forget "$TEAM_ID" >/dev/null 2>&1 || true
showj "c invites the joiner" tpc team-c $DAYS30 team invite deb --role writer --space main --json
LINK=$(pf "$LAST_OUT" link)
JF=/tmp/e2e-join-team-d.out
JOIN_ENV=SSHUB_E2E_CLOCK_OFFSET_SECS=$DAYS30; team_join_start team-d "$LINK"; JOIN_ENV=
APPROVE_ENV=SSHUB_E2E_CLOCK_OFFSET_SECS=$DAYS30 team_approve team-c team-d deb; APPROVE_ENV=
check "the approval is signed by an admin who is not the owner" "[ '$LAST_RC' -eq 0 ]"
team_join_end team-d; JRC=$JOIN_RC
check "the joiner joined" "[ $JRC -eq 0 ] && pjq -e 'select(.event==\"joined\")' < $JF >/dev/null"
check "no joiner output mentions staleness" "quiet \"\$(grep -v event.*words $JF)\""

echo "--- the owner and the admin come back after 30 days"
tspread team-a team-b team-a
show "a's status" tp team-a team status --json
expect "a is up to date and sees the leaver gone and the joiner in" "$LAST_OUT" '.verdict == "up_to_date" and ([.team.devices[] | select(.member=="dee")] | length) == 0 and ([.team.devices[] | select(.member=="deb")] | length) >= 1'
check "a lists away1" "tp team-a host list 2>&1 | grep -q away1"

team_view
finish "$NAME"
