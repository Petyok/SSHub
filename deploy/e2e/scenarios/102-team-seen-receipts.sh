#!/bin/sh
# timeout: 2400
# 102: receipts of a removal (design 4.4, plan 3.9). a (owner) removes d. a's status for admins shows `reported by N of M devices`:
# N grows as the other members' next rounds report the removal; a device that has not synced stays in `missing` with its age. No
# member is refused or prompted for it: c, which never syncs, still works (exit 0, no admin lines, nothing about receipts).
# Hostile records (plan 3.15 item 12, `team-forge seen` and `put-seen` on the Hub): a valid record is accepted; the same counter again
# (replay), a LOWER counter after a higher one (counter reset) and a timestamp ten days ahead are rejected, and none of the rejected ones changes
# the count a sees. Not driven here: a record signed by a device above its cut, and a Hub that hides a removal from one member (the silent device c
# below is the natural stand-in for the second).
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=102-team-seen-receipts
team_require "$NAME"

reset_team
hub_init
team_create team-a acme
for who in "team-b bea writer" "team-c cy writer" "team-d dee writer"; do
  set -- $who
  team_invite team-a "$2" "$3" --space main
  team_join "$1" "$LINK" team-a "$2"
done
tspread team-a team-b team-c team-d team-a
DMEM=$(member_id team-a dee); CDEV=$(member_dev team-a cy)
tsync team-a
show "team-a removes d" tp team-a team remove "$DMEM" --yes
check "the removal is signed" "[ '$LAST_RC' -eq 0 ]"
tsync team-a
st=$(tp team-a team status --json)
expect "a has one receipt for the removal and not every device has reported" "$st" '(.team.receipts | length) == 1 and .team.receipts[0].reported < .team.receipts[0].total'
T0=$(pf "$(printf '%s' "$st" | pjq -c '.team.receipts[0]')" total)
R0=$(pf "$(printf '%s' "$st" | pjq -c '.team.receipts[0]')" reported)
echo "reported $R0 of $T0 right after the removal"

echo "--- b syncs and reports; c stays silent"
tspread team-b team-a
st=$(tp team-a team status --json)
R1=$(pf "$(printf '%s' "$st" | pjq -c '.team.receipts[0]')" reported)
check "the count went up by b's report" "[ '$R1' -gt '$R0' ]"
expect "c's device is listed as missing with an age" "$st" "any(.team.receipts[0].missing[]; .device == \"$CDEV\" and (.age | type) == \"number\")"
show "team-a team status (text)" tp team-a team status
check "the text says reported by N of M" "printf '%s' \"\$LAST_OUT\" | grep -Eq 'reported by [0-9]+ of [0-9]+'"

echo "--- nobody is refused or prompted"
show "team-c team status without ever syncing" tp team-c team status --json
check "c works (exit 0)" "[ '$LAST_RC' -eq 0 ]"
expect "c is an ordinary writer with no admin lines and no receipts" "$LAST_OUT" '.team.admin_lines == [] and .team.receipts == []'
check "c's text says nothing about receipts" "! tp team-c team status 2>&1 | grep -qi -e 'reported by [0-9]' -e receipt -e 'Removal '"

echo "--- c syncs: the last report arrives and nothing is missing"
tspread team-c team-a
st=$(tp team-a team status --json)
expect "every device has reported" "$st" '.team.receipts[0].reported == .team.receipts[0].total and (.team.receipts[0].missing | length) == 0'

echo "--- hostile seen records (3.15 item 12)"
CKEY=$(forge_key team-c)
HEADS=$(heads_json team-c roster)
check "c's heads were read from its own roster database" "printf '%s' '$HEADS' | pjq -e 'length >= 1' >/dev/null"
NOW=$(date +%s)
show "a valid record, counter 100" seen_put team-c "$CKEY" 100 null "$HEADS"
expect "it is accepted" "$LAST_OUT" '.outcome == "accepted"'
R_BEFORE=$(tp team-a team status --json | pjq -r '.team.receipts[0].reported')
show "the same counter again (replay)" seen_put team-c "$CKEY" 100 null "$HEADS"
expect "a replayed record is rejected" "$LAST_OUT" '.outcome == "rejected"'
show "a lower counter after a higher one (counter reset)" seen_put team-c "$CKEY" 5 null "$HEADS"
expect "a reset counter is rejected" "$LAST_OUT" '.outcome == "rejected"'
show "a timestamp ten days in the future" seen_put team-c "$CKEY" 101 "$((NOW + 864000))" "$HEADS"
expect "a future-dated record is rejected" "$LAST_OUT" '.outcome == "rejected"'
check "none of the rejected records changed what a sees" "[ \"\$(tp team-a team status --json | pjq -r '.team.receipts[0].reported')\" = '$R_BEFORE' ]"

team_view
finish "$NAME"
