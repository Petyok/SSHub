#!/bin/sh
# timeout: 5400
# 103k [G]: k_eff on a `company` team (k = 2). Stage 1 cap (plan 3.15 rulings): at most two admin-or-owner members (the owner and one admin); a third
# is refused cosign-later. `team status` k_eff is the value for the NEXT admin add: 1 with the owner alone, 2 with two admin-or-owner members. The owner
# cuts an admin alone (rank). Three-admin cases (a junior admin cutting a senior one, a senior admin cutting a junior one, a fourth admin) are on the
# Stage 3 list of the lane handoff.
#   (a) the owner alone (k_eff 1) adds a second admin by one signature; k_eff is then 2.
#   (b) exactly two admin-or-owner members: the owner cuts the other alone.
#   (c) owner + one admin: adding a third admin by one signature is refused (cosign text, nothing changes); the one admin replaces the Hub without any
#       cosign (HubKey is not admin-level).
#   (e) a role change concurrent with a cut of the same member stays cut in every arrival order (run twice).
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=103k-team-keff-and-dominance
team_require "$NAME"

echo "=== (a) one admin adds a second"
reset_team
hub_init
team_create team-a acme company
st=$(tp team-a team status --json)
expect "a company team with one admin has k 2 and k_eff 1" "$st" '.team.k == 2 and .team.k_eff == 1'
team_invite team-a bea admin --space main
team_join team-b "$LINK" team-a bea
tspread team-a team-b team-a
check "the second admin is an admin on both devices, added by one signature" "[ \"\$(member_role team-a bea)\" = admin ] && [ \"\$(member_role team-b bea)\" = admin ]"
st=$(tp team-a team status --json)
expect "with two admin-or-owner members k_eff (the next admin add) is 2" "$st" '.team.k == 2 and .team.k_eff == 2'

echo "=== (b) two admins: the owner cuts the other alone"
BMEM=$(member_id team-a bea)
show "team-a team remove b" tp team-a team remove "$BMEM" --yes
check "one signature is enough" "[ '$LAST_RC' -eq 0 ]"
tspread team-a team-b team-a
check "b is cut on a" "! is_member team-a bea"
tsync team-b
show "team-b team status" tp team-b team status --json
expect "b's verdict is removed" "$LAST_OUT" '.verdict == "removed"'

echo "=== (c) owner plus one admin: a third admin is refused"
reset_team
hub_init
team_create team-a acme company
for who in "team-b bea admin" "team-c cy writer" "team-d dee writer"; do
  set -- $who
  team_invite team-a "$2" "$3" --space main
  team_join "$1" "$LINK" team-a "$2"
done
tspread team-a team-b team-c team-d team-a
st=$(tp team-a team status --json)
expect "owner plus one admin: k_eff is 2" "$st" '.team.k == 2 and .team.k_eff == 2'
BMEM=$(member_id team-a bea); CMEM=$(member_id team-a cy); DMEM=$(member_id team-a dee)
show "team-a adds a third admin by one signature" tp team-a team role "$CMEM" admin
check "refused with the cosign text for adding an admin, nothing changed" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_OUT\" | grep -q \"Can't add an admin: adding another admin needs a second admin's signature\" && printf '%s' \"\$LAST_OUT\" | grep -q 'newer sshub'"
tspread team-a team-b team-c team-d
check "the team is still owner, one admin and two writers on every device" "[ \"\$(member_role team-d bea)\" = admin ] && [ \"\$(member_role team-d cy)\" = writer ] && [ \"\$(member_role team-d dee)\" = writer ]"

echo "--- one admin replaces the Hub alone (HubKey is not admin-level)"
hub_init team-hub2 team-hub2:2222 restore
showj "team-b team hub-rekey to the new Hub (no cosign)" tp team-b team hub-rekey --claim "$CLAIM" --json
check "every domain is done by one admin" "[ '$LAST_RC' -eq 0 ] && printf '%s' '$LAST_OUT' | pjq -e 'all(.domains[]; .done == true)' >/dev/null"
tspread team-b team-a team-c team-d
check "a follows to the new Hub" "[ \"\$(tp team-a team list --json | pjq -r '.[0].hub')\" = team-hub2:2222 ]"

echo "=== (e) a role change concurrent with a cut stays cut in every arrival order"
for order in "b a" "a b"; do
  echo "--- the Hub hears from: $order first"
  reset_team
  hub_init
  team_create team-a acme company
  team_invite team-a bea admin --space main
  team_join team-b "$LINK" team-a bea
  team_invite team-a cy writer --space main
  team_join team-c "$LINK" team-a cy
  tspread team-a team-b team-c team-a
  CMEM=$(member_id team-a cy)
  show "team-b removes c, offline" tp team-b team remove "$CMEM" --yes --confirm-stale
  check "one admin signs the cut" "[ '$LAST_RC' -eq 0 ]"
  show "team-a changes c to reader, offline" tp team-a team role "$CMEM" reader
  check "a's own view accepts it" "[ '$LAST_RC' -eq 0 ]"
  for who in $order; do tsync team-$who; done
  tspread team-a team-b team-a
  for p in team-a team-b; do
    check "$p: c is cut (not a member, not an admin)" "! is_member $p cy"
  done
  tsync team-c
  show "team-c team status" tp team-c team status --json
  expect "c's verdict is removed" "$LAST_OUT" '.verdict == "removed"'
done

team_view
finish "$NAME"
