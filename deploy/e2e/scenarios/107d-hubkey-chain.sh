#!/bin/sh
# timeout: 3600
# 107d [G]: the Hub address is a signed chain (design 6, `HubKey` with generation and prev). a moves acme from team-hub to team-hub2
# (generation 2) and then back to a rebuilt team-hub (generation 3). b follows each step through the roster only; after the second move
# b talks to team-hub:2222 again and a host published there arrives. Both `hub-rekey` calls report every domain done, and the roster
# holds exactly three HubKey-bearing states in order (the genesis and two moves) with no gap.
# A REPLAY of the generation-2 HubKey (its exact body re-signed by a as a new op, plan 3.15 item 12) is stored void or rejected and moves nobody
# back to team-hub2. Not driven here: siblings by senior signer and equal rank both void (needs two signers of one rank, in the authority matrix),
# an out-of-band address without a fingerprint (a Stage 1 unit test).
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=107d-hubkey-chain
team_require "$NAME"

reset_team
hub_init
team_create team-a acme
team_invite team-a bea writer --space main
team_join team-b "$LINK" team-a bea
tspread team-a team-b

echo "--- move 1: team-hub -> team-hub2"
hub_init team-hub2 team-hub2:2222 restore
showj "team-a team hub-rekey (to team-hub2)" tp team-a team hub-rekey --claim "$CLAIM" --json
check "every domain is done" "[ '$LAST_RC' -eq 0 ] && printf '%s' '$LAST_OUT' | pjq -e 'all(.domains[]; .done == true)' >/dev/null"
tspread team-a team-b
check "b follows to team-hub2" "[ \"\$(tp team-b team list --json | pjq -r '.[0].hub')\" = team-hub2:2222 ]"
add_host team-a on-hub2
check "a publishes on team-hub2" "tp team-a team publish on-hub2 --space main"
tspread team-a team-b
check "b has it" "tp team-b host list 2>&1 | grep -q on-hub2"

echo "--- move 2: team-hub2 -> a rebuilt team-hub"
check "the old team-hub is wiped to a fresh restore" "$C exec -T -u hub team-hub sh -c 'cd \"\$HOME/.local/share/sshub\" && rm -rf teams team-hub/device.key team-hub/claim.hash team-hub/claim.restore team-hub/authorized_keys.rendered*'"
hub_init team-hub "$HUBADDR" restore
showj "team-a team hub-rekey (back to team-hub)" tp team-a team hub-rekey --claim "$CLAIM" --json
check "every domain is done again" "[ '$LAST_RC' -eq 0 ] && printf '%s' '$LAST_OUT' | pjq -e 'all(.domains[]; .done == true)' >/dev/null"
tspread team-a team-b
check "b follows back to team-hub" "[ \"\$(tp team-b team list --json | pjq -r '.[0].hub')\" = team-hub:2222 ]"
add_host team-a on-hub1-again
check "a publishes on the rebuilt team-hub" "tp team-a team publish on-hub1-again --space main"
tspread team-a team-b team-a
check "b has it" "tp team-b host list 2>&1 | grep -q on-hub1-again"
check "no host was lost on the way" "tp team-b host list 2>&1 | grep -q on-hub2"

echo "--- the signed chain has no gap"
N=$(tsq team-a roster "SELECT count(*) FROM sync_ops WHERE kind LIKE '%HubKey%' AND state='applied'")
echo "applied HubKey ops on a: $N"
check "exactly two signed moves are applied (generations 2 and 3, on top of the genesis)" "[ '$N' = 2 ]"
check "b holds the same two" "[ \"\$(tsq team-b roster \"SELECT count(*) FROM sync_ops WHERE kind LIKE '%HubKey%' AND state='applied'\")\" = 2 ]"

echo "--- a replay of the generation-2 HubKey does not move anybody back"
HK2=$(tsq team-a roster "SELECT cast(canonical as text) FROM sync_ops WHERE kind='HubKey' ORDER BY lamport LIMIT 1" | pjq -c '.body.Team.HubKey')
check "the first move's body was read from a's roster (it names team-hub2)" "printf '%s' '$HK2' | pjq -e '.hub.address == \"team-hub2:2222\"' >/dev/null"
AKEY=$(forge_key team-a)
RSPEC=$(printf '{"signer":{"file":"%s"},"domain":"%s","seq":null,"lamport":null,"prev":null,"epoch":0,"ts":null,"tip":null,"db":{"team":"%s","domain":"%s"},"body":{"Team":{"HubKey":%s}}}' "$AKEY" "$TEAM_ID" "$TEAM_ID" "$TEAM_ID" "$HK2")
show "team-a signs the old HubKey again as a new op" forge_sign team-a "$RSPEC" /tmp/e2e-replay.json
check "signed" "[ '$LAST_RC' -eq 0 ]"
show "team-a ingests the replay" forge_ingest team-a /tmp/e2e-replay.json "$TEAM_ID"
expect "the replay is rejected or stored void" "$LAST_OUT" '.outcome == "rejected" or .state == "void"'
tspread team-a team-b team-a
check "b still talks to team-hub:2222" "[ \"\$(tp team-b team list --json | pjq -r '.[0].hub')\" = team-hub:2222 ]"
echo "HubKey ops on a: $(tsq team-a roster "SELECT group_concat(lamport||':'||state||':'||coalesce(reason,''), ' ') FROM sync_ops WHERE kind='HubKey'")"
check "exactly two HubKey ops are applied (the replay is not one of them)" "[ \"\$(tsq team-a roster \"SELECT count(*) FROM sync_ops WHERE kind='HubKey' AND state='applied'\")\" = 2 ]"

team_view
finish "$NAME"
