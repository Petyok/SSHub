#!/bin/sh
# timeout: 2400
# 109 [G]: a client older than the team's minimum format (design 8.x, plan 3.4 and the hook SSHUB_E2E_TEAM_FORMAT). a creates acme with the
# format hook at 2, so the team's min_format is 2; b joins with format 2 too. Later b runs as a normal build (format 1): its next round
# is refused AFTER the handshake with `update needed: 2`, the status verdict is `update_needed` with the one command, b's local copy is
# untouched and readable, and nothing b has written is lost or sent in a format the team cannot read. a (format 2) is unaffected.
# A team created under SSHUB_E2E_TEAM_FORMAT=N gets min_format N (plan 3.15 item 3); the status verdict is `update_needed` with the human line
# `Update needed: sshub <version>: <command>`, or `Update needed: a newer sshub that speaks team format <n>: <command>` when the release is unknown (3.12).
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=109-team-mixed-format
team_require "$NAME"

F2="env SSHUB_E2E_TEAM_FORMAT=2"
reset_team
hub_init
hub_hooks SSHUB_E2E_TEAM_FORMAT=2   # the Hub is a format-2 build too: a format-1 Hub refuses a team whose minimum is 2
showj "team-a creates acme at format 2" peer team-a $F2 $SSHUB team create acme --hub "$HUBADDR" --claim "$CLAIM" --json
TEAM_ID=$(pf "$LAST_OUT" team); SPACE_ID=$(pf "$LAST_OUT" space)
check "created" "[ '$LAST_RC' -eq 0 ] && [ -n '$TEAM_ID' ]"
showj "team-a invites b" peer team-a $F2 $SSHUB team invite bea --role writer --space main --json
LINK=$(pf "$LAST_OUT" link)
JF=/tmp/e2e-join-team-b.out
JOIN_ENV=SSHUB_E2E_TEAM_FORMAT=2; team_join_start team-b "$LINK"; JOIN_ENV=
APPROVE_ENV=SSHUB_E2E_TEAM_FORMAT=2 team_approve team-a team-b bea; APPROVE_ENV=
check "a approves b" "[ '$LAST_RC' -eq 0 ]"
team_join_end team-b
check "b joined at format 2" "pjq -e 'select(.event==\"joined\")' < $JF >/dev/null"
add_host team-a before-update
check "a publishes before-update at format 2" "peer team-a $F2 $SSHUB team publish before-update --space main"
for p in team-a team-b team-a; do peer $p $F2 $SSHUB sync-now --team "$TEAM_ID" --format json >/dev/null 2>&1 || true; done
check "b has before-update" "peer team-b $F2 $SSHUB host list 2>&1 | grep -q before-update"

echo "--- b now runs as a normal build (format 1)"
check "b writes a personal-for-team change locally while old" "tp team-b host add --name b-local --address bl.internal"
show "team-b sync-now --team (format 1)" tp team-b sync-now --team "$TEAM_ID" --format json
check "the round is refused, not crashed" "[ '$LAST_RC' -ne 0 ] || printf '%s' \"\$LAST_OUT\" | grep -qi 'update'"
show "team-b team status --json" tp team-b team status --json
expect "the verdict is update_needed" "$LAST_OUT" '.verdict == "update_needed"'
show "team-b team status" tp team-b team status
check "the human line gives the version and one command" "printf '%s' \"\$LAST_OUT\" | grep -Eq 'Update needed: (a newer sshub that speaks team format [0-9]+|sshub [0-9]+\\.[0-9]+[^:]*): .+'"
check "b's local copy is intact and readable" "tp team-b host list 2>&1 | grep -q before-update && tp team-b host list 2>&1 | grep -q b-local"
echo "--- a keeps working at format 2"
add_host team-a after-update
check "a publishes after-update" "peer team-a $F2 $SSHUB team publish after-update --space main"
peer team-a $F2 $SSHUB sync-now --team "$TEAM_ID" --format json >/dev/null 2>&1 || true
show "team-a team status" peer team-a $F2 $SSHUB team status --json
expect "a is up to date" "$LAST_OUT" '.verdict == "up_to_date"'
check "b did not receive after-update (refused after Auth)" "! tp team-b host list 2>&1 | grep -q after-update"
check "the Hub shows no op of b after the refusal" "[ \"\$(hsq share-$SPACE_ID \"SELECT count(*) FROM sync_ops WHERE kind='HostUpsert' AND state='applied' AND substr(device_id,1,16) = '\$(member_dev team-a bea)'\")\" = 0 ]"

team_view
finish "$NAME"
