#!/bin/sh
# timeout: 2400
# 109b: before an admin raises the team's minimum format the Hub tells how many devices would be refused (plan 3.4 `domain_min_format`,
# `last format per device`). a and c sync at format 2 (hook), b only ever at format 1. a runs the pre-check for 2: exactly b is listed as
# behind; raising it is then a separate, explicit step after which b is refused with the update-needed verdict and a, c keep working.
# Uses `team policy [--min-format N] [--check] [--json]` (plan 3.15 item 3): `--check` prints {"min_format":N,"behind":[...]} and signs nothing;
# `--min-format N` alone applies it; a minimum above what the build supports is refused with the contract text.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=109b-team-format-precheck
team_require "$NAME"

F2="env SSHUB_E2E_TEAM_FORMAT=2"
reset_team
hub_init
team_create team-a acme
for who in "team-b bea writer" "team-c cy writer"; do
  set -- $who
  team_invite team-a "$2" "$3" --space main
  team_join "$1" "$LINK" team-a "$2"
done
tspread team-a team-b team-c team-a
echo "--- a and c are on format 2, b stays on format 1"
for p in team-a team-c team-a; do peer $p $F2 $SSHUB sync-now --team "$TEAM_ID" --format json >/dev/null 2>&1 || true; done
tsync team-b
BDEV=$(member_dev team-a bea)

showj "team-a checks a raise to format 2" peer team-a $F2 $SSHUB team policy --min-format 2 --check --json
expect "exactly b is behind" "$LAST_OUT" ".min_format == 2 and (.behind | length) == 1 and .behind[0].device == \"$BDEV\""
show "the check changed nothing: b is still up to date" tp team-b team status --json
expect "b is up to date" "$LAST_OUT" '.verdict == "up_to_date"'

echo "--- a minimum above what this build supports is refused"
show "team-a raises the minimum to 3 (a supports 2)" peer team-a $F2 $SSHUB team policy --min-format 3
check "refused with the contract text" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_OUT\" | grep -q \"Can't raise the minimum version: 3 is newer than this sshub supports (2). It needs a newer sshub.\""

echo "--- the raise is explicit"
show "team-a raises the minimum to 2" peer team-a $F2 $SSHUB team policy --min-format 2
check "signed by the admin" "[ '$LAST_RC' -eq 0 ]"
for p in team-a team-c team-a; do peer $p $F2 $SSHUB sync-now --team "$TEAM_ID" --format json >/dev/null 2>&1 || true; done
tsync team-b
show "team-b team status --json" tp team-b team status --json
expect "b is refused with update_needed" "$LAST_OUT" '.verdict == "update_needed"'
show "team-c team status --json" peer team-c $F2 $SSHUB team status --json
expect "c keeps working" "$LAST_OUT" '.verdict == "up_to_date"'

team_view
finish "$NAME"
