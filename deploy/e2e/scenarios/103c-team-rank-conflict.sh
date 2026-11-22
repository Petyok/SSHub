#!/bin/sh
# timeout: 3000
# 103c [G]: rank between admins is frozen at the moment of the grant (design 4.3, plan 4.2). a owns acme (small preset, k_eff 1), b is
# the senior admin, c the junior admin, d a writer. (1) The junior admin cannot remove the senior one (exact refusal). (2) b (senior)
# removes c while, offline, c promotes d to admin; whichever of the two reaches the Hub first, c's promotion is above c's cut and
# void: on every device c is removed, d is still a writer, b is still an admin. Run twice with the sync order reversed.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=103c-team-rank-conflict
team_require "$NAME"

setup() {
  reset_team
  hub_init
  team_create team-a acme small
  # rank is the length of the grant chain: b is admitted by the owner, c by b (so b is senior to c), d by the owner
  team_invite team-a bea admin --space main
  team_join team-b "$LINK" team-a bea
  tspread team-a team-b
  team_invite team-b cy admin --space main
  team_join team-c "$LINK" team-b cy
  team_invite team-a dee writer --space main
  team_join team-d "$LINK" team-a dee
  tspread team-a team-b team-c team-d team-a
}

setup
BMEM=$(member_id team-a bea); CMEM=$(member_id team-a cy); DMEM=$(member_id team-a dee)
echo "--- (1) the junior admin cannot remove the senior one"
show "team-c team remove b" tp team-c team remove "$BMEM" --yes
check "refused with the rank text" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_OUT\" | grep -q \"Can't remove bea: bea is an admin, and removing an admin needs the owner or a more senior admin\""

for order in "b c" "c b"; do
  echo "=== (2) concurrent cut and promotion, the Hub hears from: $order first"
  setup
  BMEM=$(member_id team-a bea); CMEM=$(member_id team-a cy); DMEM=$(member_id team-a dee)
  show "team-b (senior) removes c, offline" tp team-b team remove "$CMEM" --yes
  check "the cut is signed" "[ '$LAST_RC' -eq 0 ]"
  show "team-c (junior) promotes d to admin, offline" tp team-c team role "$DMEM" admin
  check "c's own view accepts the promotion" "[ '$LAST_RC' -eq 0 ]"
  for who in $order; do tsync team-$who; done
  tspread team-a team-b team-d team-a
  for p in team-a team-b team-d; do
    check "$p: c is removed, d is a writer, b is an admin" "! is_member $p cy && [ \"\$(member_role $p dee)\" = writer ] && [ \"\$(member_role $p bea)\" = admin ]"
  done
  state=$(hsq roster "SELECT state||'|'||coalesce(reason,'') FROM sync_ops WHERE kind LIKE '%MemberRoleSet%' ORDER BY lamport DESC LIMIT 1")
  echo "the promotion on the Hub: $state"
  check "the Hub stores c's promotion void or never took it from the removed device" "case '$state' in ''|void\|team-void:*) true ;; *) false ;; esac"
done

team_view
finish "$NAME"
