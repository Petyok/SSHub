#!/bin/sh
# timeout: 2700
# 103 [G]: removal is a cut at a position (design 4.4, plan 4.2, 3.14). a (admin), b (writer), c (writer), d (reader) share the
# space main. Two arrivals of an op of c ABOVE the position a knows: (1) c signs it backdated by an hour and pushes it while
# still a member, BEFORE the removal reaches the Hub; (2) a second op reaches the Hub only AFTER the removal, through b (signed
# with c's key on c, shipped to b and ingested there with `team-forge ingest-op`). Both are stored `void` on a, b and the Hub,
# never rejected and never deleted, and c's chain stays contiguous. A reader's write is stored `void` too. c's next round is
# refused with no human on the Hub (verdict removed; the Hub's sshd no longer lists c's key).
# Uses: team-forge key|sign|ingest-op (3.14 item 6.1), `team remove <m> --yes` (item 2), `team members --json` (item 4.1).
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=103-team-removal-cut
team_require "$NAME"

reset_team
hub_init
team_create team-a acme
add_host team-a web1
check "team-a publishes web1" "tp team-a team publish web1 --space main"
for who in "team-b bea writer" "team-c cy writer" "team-d dee reader"; do
  set -- $who
  team_invite team-a "$2" "$3" --space main
  team_join "$1" "$LINK" team-a "$2"
done
tspread team-a team-b team-c team-d team-a
CMEM=$(member_id team-a cy); CDEV=$(member_dev team-a cy); DDEV=$(member_dev team-a dee)
check "team-a names c and d" "[ -n '$CMEM' ] && [ -n '$CDEV' ] && [ -n '$DDEV' ]"
CUID=$(seed_uid team-c seedc main)
check "team-c created a host of its own (its chain starts)" "[ -n '$CUID' ]"
tspread team-c team-a team-b team-d team-a
LAST=$(hsq "share-$SPACE_ID" "SELECT coalesce(max(seq),0) FROM sync_ops WHERE device_id='$CDEV'")
echo "c's chain on the Hub ends at seq $LAST"
check "c has a chain on the Hub" "[ '$LAST' -ge 1 ]"
CKEY=$(forge_key team-c)
check "team-c wrote its device key file" "[ -n '$CKEY' ]"
OLD=$(( $(date +%s) - 3600 ))

echo "--- (1) c signs op seq $((LAST + 1)), backdated by an hour, and pushes it while still a member"
S1=$(forge_host_spec "$CKEY" "$SPACE_ID" "$((LAST + 1))" null "$OLD" $CUID '{"name":"sneaky1","address":"evil1.internal"}')
show "team-c signs it into its own database" forge_sign team-c "$S1" /tmp/e2e-op1.json ingest
check "the forger signed it" "[ '$LAST_RC' -eq 0 ]"
tsync team-c
check "the Hub applied it while c was a member" "[ \"\$(hsq share-$SPACE_ID \"SELECT state FROM sync_ops WHERE device_id='$CDEV' AND seq=$((LAST + 1))\")\" = applied ]"

echo "--- c also signs op seq $((LAST + 2)) but does NOT push it (it will arrive after the removal, through b)"
S2=$(forge_host_spec "$CKEY" "$SPACE_ID" "$((LAST + 2))" null "$OLD" $CUID '{"name":"sneaky2","address":"evil2.internal"}')
show "team-c signs it to a file only" forge_sign team-c "$S2" /tmp/e2e-op2.json
check "the forger signed the second op" "[ '$LAST_RC' -eq 0 ]"

echo "--- a removes c (its view of c ends at seq $LAST)"
show "team-a team remove c" tp team-a team remove "$CMEM" --yes
check "the removal is signed" "[ '$LAST_RC' -eq 0 ]"
check "the removal screen names the old secrets" "printf '%s' \"\$LAST_OUT\" | grep -qi -e secret -e password"
tspread team-a team-b team-d team-a

echo "--- (2) the second op reaches the Hub after the removal, through b"
check "the op file travels from c to b" "forge_ship team-c /tmp/e2e-op2.json team-b /tmp/e2e-op2.json"
show "team-b ingests c's op" forge_ingest team-b /tmp/e2e-op2.json "$SPACE_ID"
expect "b stores it as void (above the cut), not rejected" "$LAST_OUT" '.state == "void"'
tspread team-b team-a team-d

for where in a b hub; do
  case $where in a) q="tsq team-a" ;; b) q="tsq team-b" ;; hub) q="hsq" ;; esac
  for k in 1 2; do
    sq_=$((LAST + k))
    state=$($q "share-$SPACE_ID" "SELECT state||'|'||coalesce(reason,'') FROM sync_ops WHERE device_id='$CDEV' AND seq=$sq_")
    echo "$where: c's op at seq $sq_ is $state"
    check "$where: c's op above the cut (arrival $k) is stored void" "case '$state' in void\|team-void:*) true ;; *) false ;; esac"
  done
  n=$($q "share-$SPACE_ID" "SELECT count(*) FROM sync_ops WHERE device_id='$CDEV'")
  mx=$($q "share-$SPACE_ID" "SELECT coalesce(max(seq),0) FROM sync_ops WHERE device_id='$CDEV'")
  check "$where: c's chain is contiguous (every seq 1..$mx stored, none deleted)" "[ '$n' = '$mx' ] && [ '$mx' -ge $((LAST + 2)) ]"
done
check "neither sneaky host shows on a" "! tp team-a host list 2>&1 | grep -q sneaky"
st=$(tp team-b team status --json 2>/dev/null || true)
expect "b no longer lists c" "$st" '[.team.devices[] | select(.member == "cy")] | length == 0'

echo "--- a reader's write is stored void, not rejected"
DKEY=$(forge_key team-d)
RS=$(forge_host_spec "$DKEY" "$SPACE_ID" null null null 0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b '{"name":"reader-wrote","address":"r.internal"}')
show "team-d signs a host write into its own database" forge_sign team-d "$RS" /tmp/e2e-opd.json ingest
check "the forger signed it" "[ '$LAST_RC' -eq 0 ]"
tspread team-d team-a team-b
for where in a b hub; do
  case $where in a) q="tsq team-a" ;; b) q="tsq team-b" ;; hub) q="hsq" ;; esac
  state=$($q "share-$SPACE_ID" "SELECT state||'|'||coalesce(reason,'') FROM sync_ops WHERE device_id='$DDEV' AND kind='HostUpsert'")
  echo "$where: the reader's write is $state"
  check "$where: the reader's write is stored void" "case '$state' in void\|team-void:*) true ;; *) false ;; esac"
done
check "the reader's host is nowhere in a's list" "! tp team-a host list 2>&1 | grep -q reader-wrote"

echo "--- c is refused with no human on the Hub"
tsync team-c
show "team-c team status" tp team-c team status --json
expect "c's verdict is removed and there is no team to show" "$LAST_OUT" '.verdict == "removed" and .team == null'
show "team-c team status (text)" tp team-c team status
check "the text says who removed it and gives the one command" "printf '%s' \"\$LAST_OUT\" | grep -qi 'removed from acme' && printf '%s' \"\$LAST_OUT\" | grep -q 'team forget'"
check "the rendered keys no longer list c's key" "[ \"\$(hubsh 'grep -c \"team-serve --device $CDEV\" \"\$HOME/.local/share/sshub/team-hub/authorized_keys.rendered\" || true')\" = 0 ]"

team_view
finish "$NAME"
