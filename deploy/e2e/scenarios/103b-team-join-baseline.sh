#!/bin/sh
# timeout: 1800
# 103b: a joiner into a populated space sees ONE summary and no per-item review (design 5.2 baseline). a publishes 12 hosts into
# main; b joins main. The joined event carries the space with 12 hosts; b's review queue is empty (the existing hosts are the
# baseline, approved once as a whole by joining); all 12 are in b's list.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=103b-team-join-baseline
team_require "$NAME"

reset_team
hub_init
team_create team-a acme
HOSTS=""
for n in 01 02 03 04 05 06 07 08 09 10 11 12; do add_host team-a "h$n"; HOSTS="$HOSTS h$n"; done
show "team-a publishes twelve hosts" tp team-a team publish $HOSTS --space main --json
check "twelve were published" "[ \"\$(printf '%s' '$LAST_OUT' | pjq '.published | length')\" = 12 ]"
team_invite team-a bea writer --space main
team_join team-b "$LINK" team-a bea
check "the joined event shows the space main with 12 hosts" "pjq -e 'select(.event==\"joined\") | .spaces | any(.[]; .name==\"main\" and .hosts==12)' < /tmp/e2e-join-team-b.out >/dev/null"
check "exactly one joined event (one summary)" "[ \"\$(pjq -c 'select(.event==\"joined\")' < /tmp/e2e-join-team-b.out | wc -l)\" = 1 ]"
tspread team-b team-a team-b
show "team-b team review" tp team-b team review --json
expect "no per-item review: the queue is empty" "$LAST_OUT" 'length == 0'
check "all twelve hosts are in b's list" "[ \"\$(space_hosts team-b main)\" = 12 ]"
check "b can read one of them" "tp team-b host show main/h07 2>&1 | grep -q h07"

team_view
finish "$NAME"
