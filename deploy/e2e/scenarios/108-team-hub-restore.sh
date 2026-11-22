#!/bin/sh
# timeout: 3000
# 108 [G]: a Hub that goes back in time or is rebuilt (design 6, plan 3.4 and B15). (1) Pair isolation: the Hub's whole state is replaced
# by an OLDER snapshot. Member rounds succeed with no member action (no "behind" refusal as in the personal ring); the next rounds send back
# what the Hub lost; b sees one dim rollback line in `team status` and nothing blocks. (2) A Hub rebuilt from an exported roster
# (`team-hub init --restore`) starts with the roster only: no space database exists until a member's round brings it, and the
# space's hosts come back from the members' own copies after `team hub-rekey`. The roster export is signed ops on stdout.
# `team.rollback` of `team status --json` is null or {"domains":[...]} (plan 3.15 item 5). ASSUMES: `team export-roster`
# prints a JSON array of signed ops on stdout.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=108-team-hub-restore
team_require "$NAME"

reset_team
hub_init
team_create team-a acme
team_invite team-a bea writer --space main
team_join team-b "$LINK" team-a bea
add_host team-a early1
check "a publishes early1" "tp team-a team publish early1 --space main"
tspread team-a team-b team-a
check "the volume is copied (the older Hub state)" "hub_snapshot old"

echo "--- (1) more happens, then the Hub is replaced by the older copy"
add_host team-a late1
add_host team-a late2
check "a publishes two more hosts" "tp team-a team publish late1 late2 --space main"
tspread team-a team-b team-a
check "b has both" "tp team-b host list 2>&1 | grep -q late2"
check "the Hub is rolled back to the older copy" "hub_rollback old"
check "the rolled-back Hub holds fewer host ops than a" "[ \"\$(hsq share-$SPACE_ID \"SELECT count(*) FROM sync_ops WHERE kind='HostUpsert'\")\" -lt \"\$(tsq team-a share-$SPACE_ID \"SELECT count(*) FROM sync_ops WHERE kind='HostUpsert'\")\" ]"
tsync team-b
show "b's status right after the rollback" tp team-b team status --json
check "b is not refused (exit 0, a verdict, no block)" "[ '$LAST_RC' -eq 0 ] && printf '%s' \"\$LAST_OUT\" | pjq -e '.verdict' >/dev/null"
expect "b sees the one dim rollback notice" "$LAST_OUT" '.team.rollback != null and (.team.rollback.domains | length) >= 1'
tspread team-a team-b team-a
check "the Hub has its host ops back (the members re-sent them)" "[ \"\$(hsq share-$SPACE_ID \"SELECT count(*) FROM sync_ops WHERE kind='HostUpsert'\")\" -ge 3 ]"
show "a's status" tp team-a team status --json
expect "a is up to date" "$LAST_OUT" '.verdict == "up_to_date"'
check "nothing was lost: b still lists all three" "for n in early1 late1 late2; do tp team-b host list 2>&1 | grep -q \$n || exit 1; done"

echo "--- (2) a Hub rebuilt from an exported roster"
showj "team-a team export-roster" tp team-a team export-roster
check "the export is signed ops, one WireOp (canonical, sig) per line" "printf '%s\n' '$LAST_OUT' | pjq -s -e 'length >= 1 and all(.[]; (.canonical | type) == \"string\" and (.sig | test(\"^[0-9a-f]{128}$\")))' >/dev/null"
hub_init team-hub2 team-hub2:2222 restore
CL2=$CLAIM
check "before the re-key the new Hub has no database of the team" "[ \"\$(hub2sh 'find \"\$HOME/.local/share/sshub/teams\" -name \"*.db\" 2>/dev/null | wc -l')\" = 0 ]"
showj "team-a team hub-rekey to the new Hub" tp team-a team hub-rekey --claim "$CL2" --json
check "every domain is done" "[ '$LAST_RC' -eq 0 ] && printf '%s' '$LAST_OUT' | pjq -e 'all(.domains[]; .done == true)' >/dev/null"
check "the new Hub has the roster and no space database yet" "[ \"\$(hub2sh 'find \"\$HOME/.local/share/sshub/teams\" -name \"roster.db\" | wc -l')\" = 1 ]"
tspread team-a team-b team-a
check "after the members' rounds the space database exists on the new Hub" "[ \"\$(hub2sh 'find \"\$HOME/.local/share/sshub/teams\" -name \"share-*.db\" | wc -l')\" = 1 ]"
check "all hosts are on the new Hub again" "[ \"\$(h2sq share-$SPACE_ID \"SELECT count(*) FROM sync_ops WHERE kind='HostUpsert'\")\" -ge 3 ]"
check "b still has everything" "for n in early1 late1 late2; do tp team-b host list 2>&1 | grep -q \$n || exit 1; done"

team_view
finish "$NAME"
