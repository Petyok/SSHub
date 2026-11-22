#!/bin/sh
# timeout: 1500
# 107 [G]: the claim door (design 6, plan 3.10 and 3.14 item 7). `team-hub init --address` prints one claim string (alone on stdout in text
# mode); the first `team create` with it works and pins the Hub's fingerprint and id; the same claim is dead afterwards; a claim
# carrying another host-key fingerprint, or a wrong code, is refused before anything is stored and does not burn the real claim.
# The claim line of authorized_keys matches its template exactly and disappears with the claim; a second `team-hub init` and a
# second claim-serve are refused with the contract's texts.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=107-team-bootstrap-claim
team_require "$NAME"

# claim string <-> JSON text (base64url without padding, 3.10)
claim_json() { printf '%s' "${1#sshub-claim:1:}" | tr '_-' '/+' | $C exec -T team-hub sh -c 'cat | { base64 -d 2>/dev/null; true; }'; }
claim_pack() { printf '%s' "$1" | $C exec -T team-hub sh -c 'base64 -w0' | tr '/+' '_-' | tr -d '='; }
RK='$HOME/.local/share/sshub/team-hub/authorized_keys.rendered'

reset_team
echo "--- text mode prints the claim alone on stdout"
TXT=$($C exec -T -u hub team-hub sshub team-hub init --address "$HUBADDR" 2>/dev/null)
check "stdout is one line holding the claim string" "[ \"\$(printf '%s\n' '$TXT' | wc -l)\" = 1 ] && case '$TXT' in sshub-claim:1:*) true ;; *) false ;; esac"
FIRST=$TXT
check "the rendered keys hold exactly one claim line" "[ \"\$(hubsh 'grep -c team-claim-serve \"$RK\"')\" = 1 ]"
check "the claim line matches its template" "hubsh 'grep team-claim-serve \"$RK\"' | grep -Eq '^restrict,command=\"sshub team-claim-serve( --restore)?\" ssh-ed25519 [A-Za-z0-9+/]{68}\$'"

echo "--- a claim naming another host-key fingerprint is refused and stores nothing"
J=$(claim_json "$FIRST")
BAD=$(printf '%s' "$J" | pjq -c '.hub_fp = ("00" * 32)')
BADCLAIM="sshub-claim:1:$(claim_pack "$BAD")"
showj "team-a team create with a tampered fingerprint" tp team-a team create acme --hub "$HUBADDR" --claim "$BADCLAIM" --json
check "the tampered claim is refused with the create text" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_ERR\" | grep -q \"Can't create the team:\""
check "team-a stored no team" "[ \"\$(tsh team-a 'find \"\$HOME/.local/share/sshub\" -path \"*/teams/*\" -name \"*.db\" 2>/dev/null | wc -l')\" = 0 ]"

echo "--- a claim with a wrong code is refused by the door and does not burn the real claim"
WRONG=$(printf '%s' "$J" | pjq -c '.code = ("ab" * 32)')
WCLAIM="sshub-claim:1:$(claim_pack "$WRONG")"
showj "team-a team create with a wrong code" tp team-a team create acme --hub "$HUBADDR" --claim "$WCLAIM" --json
check "the wrong code is refused: the claim string is not valid for this Hub" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_ERR\" | grep -q 'the claim string is not valid for this Hub'"
check "the claim line is still there" "[ \"\$(hubsh 'grep -c team-claim-serve \"$RK\"')\" = 1 ]"

echo "--- the real claim works once"
CLAIM=$FIRST
team_create team-a acme
show "team-a team status" tp team-a team status --json
expect "team-a is up to date and the owner of acme" "$LAST_OUT" '.verdict == "up_to_date" and .team.name == "acme" and .team.role == "owner"'
check "the Hub keeps no claim hash any more" "[ \"\$(hubsh 'test -e \"\$HOME/.local/share/sshub/team-hub/claim.hash\" && echo yes || echo no')\" = no ]"
check "no claim line is left in the rendered keys" "[ \"\$(hubsh 'grep -c team-claim-serve \"$RK\" || true')\" = 0 ]"

echo "--- the same claim is dead"
showj "team-b team create with the used claim" tp team-b team create other --hub "$HUBADDR" --claim "$FIRST" --json
check "the used claim is refused: the Hub refused the claim key" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_ERR\" | grep -q \"Can't create the team: the Hub at .* refused the claim's key (\""
showj "a second team-hub init on the same Hub" $C exec -T -u hub team-hub sshub team-hub init --address "$HUBADDR" --json
check "a Hub with a team cannot be initialised again" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_ERR\" | grep -q \"Can't initialise: this Hub already has a team.\""
show "the claim door answers a late caller" hubsh 'SSH_ORIGINAL_COMMAND= sshub team-claim-serve </dev/null'
check "claim-serve says the Hub is set up" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_OUT\" | grep -q \"Can't claim: this Hub is already set up.\""

team_view
finish "$NAME"
