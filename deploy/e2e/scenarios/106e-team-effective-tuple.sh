#!/bin/sh
# timeout: 3000
# 106e [G]: tier B follows the effective values, not only the changed fields (design 5.2, plan A5). (1) A host planted and then used as a
# hop by another host is held on b. (2) A host with no dangerous field never prompts. (3) The first-seen marker counts from b's own
# first sight: a host whose op is dated 2001 by the author is still "first seen now" on b. (4) A pin captured at publish: the first pin
# on a new host applies; a changed pin on an existing host is held. Not driven here (needs group verbs the Stage 1 CLI does not have): group
# defaults filled with new hosts, moving a host into a group with a dangerous default, re-parenting; the held-author cap line (needs a flood
# of 5000 changes; scenario 90 style).
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=106e-team-effective-tuple
team_require "$NAME"

reset_team
hub_init
team_create team-a acme
team_invite team-a bea writer --space main
team_join team-b "$LINK" team-a bea
tspread team-a team-b

echo "--- (1) a planted host used as a hop is held"
check "a publishes the host planted" "tp team-a host add --name planted --address planted.internal && tp team-a team publish planted --space main"
tspread team-a team-b
show "b's queue" tp team-b team review --json
expect "planting alone holds nothing" "$LAST_OUT" 'length == 0'
check "a publishes a host that uses it as a hop" "tp team-a host add --name viaplant --address vp.internal && tp team-a host edit --name viaplant --set-proxy-jump planted && tp team-a team publish viaplant --space main"
tspread team-a team-b
show "b's queue" tp team-b team review --json
expect "the host using the planted hop is held" "$LAST_OUT" 'length == 1 and (.[0].summary | test("planted|hop|proxy"; "i"))'

echo "--- (2) a host with no dangerous field never prompts"
check "a publishes an ordinary host" "tp team-a host add --name calm1 --address calm.internal && tp team-a team publish calm1 --space main"
tspread team-a team-b
check "it applies at once" "tp team-b host list 2>&1 | grep -q calm1"

echo "--- (3) first seen counts from b's own first sight"
AKEY=$(forge_key team-a)
AUID=$(seed_uid team-a seedold main)
SPEC=$(forge_host_spec "$AKEY" "$SPACE_ID" null null 978307200 "$AUID" '{"name":"old-dated","address":"old.internal"}')
show "team-a signs a host write dated 2001 into its database" forge_sign team-a "$SPEC" /tmp/e2e-old.json ingest
check "signed" "[ '$LAST_RC' -eq 0 ]"
tspread team-a team-b
show "b reads old-dated" tp team-b host show main/old-dated --format json
NOW=$(date +%s)
FS=$(pf "$LAST_OUT" team | pjq -r '.first_seen // empty' 2>/dev/null)
FS=${FS:-$(printf '%s' "$LAST_OUT" | pjq -r '.team.first_seen')}
echo "first_seen on b: $FS (now $NOW)"
check "first seen is within the last ten minutes, not 2001" "[ -n '$FS' ] && [ '$FS' -ge $((NOW - 600)) ] && [ '$FS' -le $((NOW + 600)) ]"

echo "--- (4) pins"
check "a has a personal host pinned at team-c:2222" "tp team-a host add --name pinned --address team-c --port 2222"
showj "a publishes it (the pin of its host key is captured at publish)" tp team-a team publish pinned --space main --json
P1=$(pf "$LAST_OUT" published | pjq -r '.[0].pin // empty')
check "the first publish captured a pin" "[ -n '$P1' ]"
tspread team-a team-b
show "b's queue after the first pin" tp team-b team review --json
expect "a first pin on a NEW host holds nothing" "$LAST_OUT" 'all(.[]; (.summary | test("pin"; "i") | not))'
check "a moves the host to team-d (another host key)" "tp team-a host edit --name pinned --set-address team-d"
showj "a publishes it again" tp team-a team publish pinned --space main --json
P2=$(pf "$LAST_OUT" published | pjq -r '.[0].pin // empty')
check "the pin changed" "[ -n '$P2' ] && [ '$P1' != '$P2' ]"
tspread team-a team-b
show "b's queue" tp team-b team review --json
expect "the changed pin on an existing host is held" "$LAST_OUT" 'any(.[]; .summary | test("pin|fingerprint|key"; "i"))'

team_view
finish "$NAME"
