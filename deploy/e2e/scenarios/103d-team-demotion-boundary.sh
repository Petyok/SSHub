#!/bin/sh
# timeout: 2400
# 103d [G]: a role change takes effect at a position of the demoted device's own chain (design 4.3, `RoleBoundary` by
# (device, seq)), never by a clock. b (writer) publishes a host that a already knows; offline, b publishes a second one; a demotes
# b to reader, the boundary being the last op of b that a knew. When b syncs, the first host stays applied and the second is stored
# `void` on every device and the Hub: arrival order does not matter.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=103d-team-demotion-boundary
team_require "$NAME"

reset_team
hub_init
team_create team-a acme small
team_invite team-a bea writer --space main
team_join team-b "$LINK" team-a bea
tsync team-b
add_host team-b known1
add_host team-b offline1
check "b publishes known1" "tp team-b team publish known1 --space main"
tspread team-b team-a team-b
check "a knows known1" "tp team-a host list 2>&1 | grep -q known1"
BDEV=$(member_dev team-a bea); BMEM=$(member_id team-a bea)

echo "--- b writes offline1 and has not synced; a demotes b"
check "b publishes offline1 (not synced)" "tp team-b team publish offline1 --space main"
show "team-a team role b reader" tp team-a team role "$BMEM" reader
check "the demotion is signed" "[ '$LAST_RC' -eq 0 ]"
tsync team-a
echo "--- b syncs after the demotion"
tspread team-b team-a team-b
for where in a b hub; do
  case $where in a) q="tsq team-a" ;; b) q="tsq team-b" ;; hub) q="hsq" ;; esac
  rows=$($q "share-$SPACE_ID" "SELECT seq||'|'||state FROM sync_ops WHERE device_id='$BDEV' AND kind='HostUpsert' ORDER BY seq" | tr '\n' ';')
  echo "$where: b's host ops (seq|state): $rows"
  first=$(printf '%s' "$rows" | cut -d';' -f1 | cut -d'|' -f2); second=$(printf '%s' "$rows" | cut -d';' -f2 | cut -d'|' -f2)
  check "$where: the op a knew stays applied and the op above the boundary is void" "[ '$first' = applied ] && [ '$second' = void ]"
done
check "a lists known1 and not offline1" "tp team-a host list 2>&1 | grep -q known1 && ! tp team-a host list 2>&1 | grep -q offline1"
check "b is a reader on every device" "[ \"\$(member_role team-a bea)\" = reader ] && [ \"\$(member_role team-b bea)\" = reader ]"

team_view
finish "$NAME"
