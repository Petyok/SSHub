#!/bin/sh
# timeout: 2700
# 103g [G]: who can cut whom with one signature (design 4.3, plan 3.14 item 5.1, 3.15 caps). A `company` team has k = 2 and in Stage 1 at most two
# admin-or-owner members (the owner a and one admin b): k_eff, the value for the NEXT admin add, is 2 there. One admin alone removes a non-admin;
# adding a third admin would need a second admin's signature, which Stage 1 cannot collect: it is refused at the command line with the cosign
# text ("It needs a newer sshub"), nothing changes, and every device still lists the member as it was. Three-admin cases are in the Stage 3 list
# of the lane handoff.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=103g-team-cut-nonadmin
team_require "$NAME"

reset_team
hub_init
team_create team-a acme company
for who in "team-b bea admin" "team-c cy writer" "team-d dee writer"; do
  set -- $who
  team_invite team-a "$2" "$3" --space main
  team_join "$1" "$LINK" team-a "$2"
done
tspread team-a team-b team-c team-d team-a
st=$(tp team-a team status --json 2>/dev/null || true)
expect "a company team with two admin-or-owner members has k 2 and k_eff 2" "$st" '.team.k == 2 and .team.k_eff == 2'
BMEM=$(member_id team-a bea); CMEM=$(member_id team-a cy); DMEM=$(member_id team-a dee)

echo "--- adding another admin needs two signatures: refused until Stage 3"
show "team-a team role c admin" tp team-a team role "$CMEM" admin
check "refused with exit 1 and the cosign text for adding an admin" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_OUT\" | grep -q \"Can't add an admin: adding another admin needs a second admin's signature\" && printf '%s' \"\$LAST_OUT\" | grep -q 'newer sshub'"
check "c is still a writer" "[ \"\$(member_role team-a cy)\" = writer ]"

echo "--- one admin alone removes a non-admin"
show "team-a team remove d (a writer)" tp team-a team remove "$DMEM" --yes
check "the removal of a non-admin is signed by one admin" "[ '$LAST_RC' -eq 0 ]"
tspread team-a team-b team-c
for p in team-b team-c; do
  st=$(tp "$p" team status --json 2>/dev/null || true)
  expect "$p: d is gone from the devices" "$st" '[.team.devices[] | select(.member == "dee")] | length == 0'
done
tsync team-d
show "team-d team status" tp team-d team status --json
expect "d's own verdict is removed" "$LAST_OUT" '.verdict == "removed"'

team_view
finish "$NAME"
