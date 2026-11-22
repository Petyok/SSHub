#!/bin/sh
# timeout: 3600
# 103j [G]: a stolen recovery phrase (design 4.3 and 4.6, plan 4.2, 3.15 item 2b/2c). The owner a saved a phrase at creation; a thief on team-d
# has the printed phrase and the public ids. (1) The thief uses it with `team recovery use --cut <owner's live device>` (the cut is signed by the
# recovery key; a cut from the junior recovery device by `team remove --device` would be void by design): the live device answers explicitly with
# `team recovery reject`, the cut becomes void and the device is active again, a is still the owner, and a sibling (admin b) then cuts the
# recovery-added device alone. (2) The use is visible: b's member list shows the recovery-added device held at writer. (3) The phrase was burned by the use: a second use is refused.
# Not driven here (they need forged team ops beyond host writes or Stage 3): an admin member's recovery device held at writer until k_eff,
# concurrent registrations voiding both, the caps (the authority matrix covers them); a recovery registered by a stolen device (103f covers the
# registered-by-a-cut-device case end to end).
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=103j-team-recovery-abuse
team_require "$NAME"

reset_team
hub_init
tty_create team-a acme
PHR=$PHRASE_WORDS
OMEM=$(tp team-a team members --json | pjq -r '[.[] | select(.role=="owner") | .member][0]')
ODEV=$(tp team-a team members --json | pjq -r '[.[] | select(.role=="owner") | .device][0]')
ONAME=$(tp team-a team members --json | pjq -r '[.[] | select(.role=="owner") | .member_name][0]')
team_invite team-a bea admin --space main
team_join team-b "$LINK" team-a bea
tspread team-a team-b team-a
ARGS=$(recovery_args team-a "$OMEM")

echo "--- (1) the thief uses the phrase on team-d and cuts the owner's live device"
show "team-d team recovery use, cutting the owner's live first device" tty_use team-d "team recovery use $ARGS --cut $ODEV --no-new-phrase --json" "$PHR"
check "the thief is in" "[ '$LAST_RC' -eq 0 ]"
RDEV=$(printf '%s' "$LAST_OUT" | grep -o '"device": *"[0-9a-f]\{16\}"' | sed -n 1p | grep -o '[0-9a-f]\{16\}')
check "the recovery-added device is a second device of the owner" "[ -n '$RDEV' ] && [ '$RDEV' != '$ODEV' ]"
tspread team-d team-b team-a
echo "--- the live device rejects the recovery cut"
show "team-a team recovery reject" tp team-a team recovery reject --json
check "the live device signs the RecoveryReject (ops lists it)" "[ '$LAST_RC' -eq 0 ] && printf '%s' '$LAST_OUT' | pjq -e '(.ops | length) >= 1 and all(.ops[]; test(\"^[0-9a-f]{64}$\"))' >/dev/null"
tspread team-a team-b team-d team-a
show "team-a team status after the reject" tp team-a team status --json
expect "a is still the owner and up to date (the cut is void)" "$LAST_OUT" '.verdict == "up_to_date" and .team.role == "owner"'
state=$(hsq roster "SELECT group_concat(kind||'|'||state, ';') FROM sync_ops WHERE kind IN ('RecoveryReject','MemberRemove')")
echo "the Hub holds: $state"
check "a RecoveryReject exists and the thief's cut is void" "printf '%s' '$state' | grep -q 'RecoveryReject|' && printf '%s' '$state' | grep -q 'MemberRemove|void'"
check "the owner's first device is still active on b" "tp team-b team members --json | pjq -e --arg d '$ODEV' 'any(.[]; .device == \$d and .state == \"active\")' >/dev/null"

echo "--- (2) visible to the admins, and a sibling cuts the recovery device alone"
show "b's status" tp team-b team status --json
check "b's member list shows the recovery-added device held at writer" "tp team-b team members --json | pjq -e --arg d '$RDEV' 'any(.[]; .device == \$d and .role == \"writer\")' >/dev/null"
show "team-b cuts the recovery-added device" tp team-b team remove "$OMEM" --device "$RDEV" --yes --confirm-stale
check "one sibling is enough" "[ '$LAST_RC' -eq 0 ]"
tspread team-b team-a team-d
show "team-d's next round" tp team-d team status --json
expect "the thief's device is refused" "$LAST_OUT" '.verdict == "removed"'

echo "--- (3) the phrase was burned by the use"
show "team-c uses the same phrase" tty_use team-c "team recovery use $ARGS --no-new-phrase --json" "$PHR"
check "the second use is refused" "[ '$LAST_RC' -ne 0 ]"

team_view
finish "$NAME"
