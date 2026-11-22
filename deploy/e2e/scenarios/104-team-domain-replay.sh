#!/bin/sh
# timeout: 2400
# 104 [G]: an op signed for one domain does not count in another (design 4.1, plan 3.14 item 6.1). a is the owner of acme with the
# spaces main and ops. a signs a host write for main with the forger. Control: ingested into main on b it applies. The same signed
# bytes ingested as if they belonged to ops are `rejected` (the signature covers the domain, so it no longer verifies there), on a, b
# and the Hub; a legitimately re-signed copy for ops with the same seq and body but its own domain is a different op.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=104-team-domain-replay
team_require "$NAME"

reset_team
hub_init
team_create team-a acme
showj "team-a creates the space ops" tp team-a team space create ops --json
OPS_ID=$(pf "$LAST_OUT" space)
check "the space ops exists" "[ -n '$OPS_ID' ]"
team_invite team-a bea writer --space main --space ops
team_join team-b "$LINK" team-a bea
tspread team-a team-b team-a
AKEY=$(forge_key team-a)
echo "--- a signs a host write for main (seq and lamport from a's own database)"
RUID=$(seed_uid team-a seedrep main)
SPEC=$(forge_host_spec "$AKEY" "$SPACE_ID" null null null "$RUID" '{"name":"replayed","address":"r.internal"}')
show "team-a signs it to a file" forge_sign team-a "$SPEC" /tmp/e2e-main-op.json
check "signed" "[ '$LAST_RC' -eq 0 ]"
check "the file goes to b" "forge_ship team-a /tmp/e2e-main-op.json team-b /tmp/e2e-main-op.json"

echo "--- negative: the same bytes presented as an op of ops"
show "team-b ingests the main op as an op of ops" forge_ingest team-b /tmp/e2e-main-op.json "$OPS_ID"
expect "it is rejected" "$LAST_OUT" '.outcome == "rejected"'
check "nothing of it is stored in the ops database on b" "[ \"\$(tsq team-b share-$OPS_ID \"SELECT count(*) FROM sync_ops WHERE kind='HostUpsert'\")\" = 0 ]"
tspread team-b team-a team-b
check "the Hub holds no HostUpsert in ops either" "[ \"\$(hsq share-$OPS_ID \"SELECT count(*) FROM sync_ops WHERE kind='HostUpsert'\")\" = 0 ]"

echo "--- control: the same file ingested as an op of main applies"
show "team-b ingests it into main" forge_ingest team-b /tmp/e2e-main-op.json "$SPACE_ID"
expect "it applies in its own domain" "$LAST_OUT" '.outcome == "applied" or .state == "applied"'

echo "--- a properly signed copy for ops (same body, its own domain) is a different op and applies there"
OUID=$(seed_uid team-a seedops ops)
SPEC2=$(forge_host_spec "$AKEY" "$OPS_ID" null null null "$OUID" '{"name":"replayed","address":"r.internal"}')
show "team-a signs the copy for ops into its own ops database" forge_sign team-a "$SPEC2" /tmp/e2e-ops-op.json ingest
check "signed and ingested" "[ '$LAST_RC' -eq 0 ]"
tspread team-a team-b team-a
check "the Hub holds exactly two HostUpserts in ops (the seed and the legitimate one, not the replay)" "[ \"\$(hsq share-$OPS_ID \"SELECT count(*) FROM sync_ops WHERE kind='HostUpsert' AND state='applied'\")\" = 2 ]"

team_view
finish "$NAME"
