#!/bin/sh
# timeout: 2400
# 106b [G]: removing shared data removes only shared data (plan B8, 3.8 `PersonalHostId`). Deleting a shared host (the publisher's
# `team unpublish`, the member's `team forget`) never deletes the secret of a personal host: b's personal host pw-b keeps its saved
# password (its credential store is unchanged (personal entries)) after a's unpublish AND after b's own `team forget`; a's personal copy of a
# published host keeps its password after unpublish ("publish keeps the personal copy by default").
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=106b-team-secret-paths
team_require "$NAME"

# The personal entries only, key-sorted: the file store serialises a HashMap (raw bytes can reorder between rewrites) and holds the team's own
# `team-key:<hex16>` entry, which `team forget` correctly removes.
cred_hash() { tsh "$1" 'find "$HOME/.local/share/sshub" "$HOME/.config/sshub" -name "credentials*.json" -type f 2>/dev/null | sort | while read -r f; do jq -S "with_entries(select(.key|contains(\"team-key:\")|not))" "$f"; done | sha256sum | cut -c1-16'; }

reset_team
hub_init
team_create team-a acme
team_invite team-a bea writer --space main
team_join team-b "$LINK" team-a bea
check "b saves pw-b with a password" "printf '%s\n' '$SECRET' | tp team-b host add --name pw-b --address pwb.internal --password-stdin"
check "a saves pw-a with a password" "printf '%s\n' '$SECRET' | tp team-a host add --name pw-a --address pwa.internal --password-stdin"
check "a publishes pw-a" "tp team-a team publish pw-a --space main"
tspread team-a team-b team-a
HB=$(cred_hash team-b); HA=$(cred_hash team-a)
check "a unpublishes pw-a" "tp team-a team unpublish pw-a --space main"
tspread team-a team-b team-a
check "the publisher still has pw-a with its password (the personal copy stays)" "tp team-a host list 2>&1 | grep -q pw-a && [ '$HA' = \"\$(cred_hash team-a)\" ]"
check "b's credential store is unchanged (personal entries) after the unpublish" "[ '$HB' = \"\$(cred_hash team-b)\" ]"
show "team-b team forget" tp team-b team forget "$TEAM_ID"
check "forget succeeds" "[ '$LAST_RC' -eq 0 ]"
check "b's credential store is unchanged (personal entries) after forgetting the team" "[ '$HB' = \"\$(cred_hash team-b)\" ]"
check "b's personal host pw-b is still listed" "tp team-b host list 2>&1 | grep -q pw-b"
check "no shared host is left on b" "! tp team-b host list 2>&1 | grep -q pw-a"

team_view
finish "$NAME"
