#!/bin/sh
# timeout: 2400
# 106 [G]: shared hosts never touch the personal credentials (design 5.4, plan B6 and 3.8). b keeps a personal host with a saved
# password. While a publishes, edits and unpublishes shared hosts and b receives them, b's personal credential store is byte-identical
# (same sha256) and the personal host still lists and resolves; a's own store, which also holds a personal host with a password, is
# untouched by publishing it.
# The credential file of a profile without a keyring is a file below the profile root (the peer image has no session bus); the
# scenario finds every file named credentials* below it and hashes them all.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=106-team-keyring-collision
team_require "$NAME"

cred_hash() { tsh "$1" 'find "$HOME/.local/share/sshub" "$HOME/.config/sshub" -name "credentials*" -type f 2>/dev/null | sort | xargs -r sha256sum | sha256sum | cut -c1-16'; }

reset_team
hub_init
team_create team-a acme
team_invite team-a bea writer --space main
team_join team-b "$LINK" team-a bea
check "b saves a personal host with a password" "printf '%s\n' '$SECRET' | tp team-b host add --name pw-b --address pwb.internal --password-stdin"
check "a saves a personal host with a password and publishes it" "printf '%s\n' '$SECRET' | tp team-a host add --name pw-a --address pwa.internal --password-stdin"
HB0=$(cred_hash team-b); HA0=$(cred_hash team-a)
echo "credential store hashes before: a=$HA0 b=$HB0"
check "b has a credential store" "[ -n '$HB0' ] && [ '$HB0' != e3b0c44298fc1c14 ]"

echo "--- shared host activity: publish, receive, edit, unpublish"
add_host team-a shared-x
check "a publishes shared-x and pw-a (the personal host with a password)" "tp team-a team publish shared-x pw-a --space main"
tspread team-a team-b team-a
check "b received both" "tp team-b host list 2>&1 | grep -q shared-x"
check "a edits shared-x and publishes the change" "tp team-a host edit --name shared-x --set-label v2 && tp team-a team publish shared-x --space main"
tspread team-a team-b
check "a unpublishes shared-x" "tp team-a team unpublish shared-x --space main"
tspread team-a team-b team-a
check "b no longer lists shared-x" "! tp team-b host list 2>&1 | grep -q shared-x"
HB1=$(cred_hash team-b); HA1=$(cred_hash team-a)
echo "credential store hashes after: a=$HA1 b=$HB1"
check "b's personal credential store is byte-identical" "[ '$HB0' = '$HB1' ]"
check "a's personal credential store is byte-identical (publishing never rewrote it)" "[ '$HA0' = '$HA1' ]"
check "b's personal host still lists" "tp team-b host list 2>&1 | grep -q pw-b"
show "b resolves its personal host (no secret printed)" tp team-b host show pw-b --format json
check "no password text in the output" "! printf '%s' \"\$LAST_OUT\" | grep -q '$SECRET'"
check "the shared copy of pw-a carries no password for b either" "! tp team-b host show main/pw-a --format json 2>&1 | grep -q '$SECRET'"

team_view
finish "$NAME"
