#!/bin/sh
# timeout: 3000
# 101 [G]: hostile joins (design 6, plan 4.2). a owns acme and b is an admin. (1) A used invite link cannot be used a second time.
# (2) An invite is dead after 24 h: approving it on a clock 25 h later is refused. (3) The four words the approver types must be
# the ones the joiner shows: wrong words fail three times and nothing is added. (4) Two joiners take the same open invite; a and b
# approve DIFFERENT joiners: after the sync exactly one of them is a member (the lowest op hash wins on every device) and the loser
# is re-invited and joins. Not driven here (no hook reaches the Hub or the join screens): `screen:false` abort, a swapped joiner key,
# a second admin session, a stranger in the slot (all covered by the unit tests `join_aborts_without_both_screen_bits`,
# `join_words_change_with_team_invite_or_hub_fp`).
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=101-team-invite-hostile
team_require "$NAME"

reset_team
hub_init
team_create team-a acme
team_invite team-a bea admin --space main
team_join team-b "$LINK" team-a bea
tspread team-a team-b

echo "--- (1) a used link cannot be used again"
team_invite team-a cy writer --space main
USED=$LINK
team_join team-c "$USED" team-a cy
tspread team-a team-c
team_join_start team-d "$USED"
team_join_end team-d
tp team-d team forget "$TEAM_ID" >/dev/null 2>&1 || true
check "the second use of the same link does not join" "[ '$JOIN_RC' -ne 0 ] && ! pjq -e 'select(.event==\"joined\")' < /tmp/e2e-join-team-d.out >/dev/null 2>&1"
check "the joiner is told it was refused (JSON event, exit 1)" "[ '$JOIN_RC' -eq 1 ] && pjq -e 'select(.event==\"refused\")' < /tmp/e2e-join-team-d.out >/dev/null"
check "dee is not a member" "! is_member team-a dee"

echo "--- (2) an invite older than 24 h cannot be approved"
tspread team-a team-b
team_invite team-a dee writer --space main
EXPIRING=$LINK
team_join_start team-d "$EXPIRING"
APPROVE_ENV=SSHUB_E2E_CLOCK_OFFSET_SECS=90000 team_approve team-a team-d dee; APPROVE_ENV=
check "d showed four words" "[ \"\$(printf '%s' '$JOIN_WORDS' | tr -cs 'A-Za-z' '\\n' | grep -c .)\" -eq 4 ]"
check "the approval is refused with the contract text" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_ERR\" | grep -q \"Can't approve: the invite has expired\""
team_join_end team-d
check "dee did not join" "[ '$JOIN_RC' -ne 0 ] && ! is_member team-a dee"
tp team-d team forget "$TEAM_ID" >/dev/null 2>&1 || true

echo "--- (3) the approver must type the words the joiner shows"
team_invite team-a dee writer --space main
team_join_start team-d "$LINK"
for try in 1 2 3; do
  left=$((3 - try))
  team_approve team-a team-d dee "wrong words typed here"
  check "attempt $try is refused: the words do not match ($left attempts left)" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_ERR\" | grep -Eq \"Can't approve: the words do not match \\($left attempts? left\\)\""
done
team_approve team-a team-d dee
check "a fourth approve finds nobody waiting" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_ERR\" | grep -q \"Can't approve: no one is waiting on this invite\""
team_join_end team-d
check "the joiner ends with too many wrong tries (non-zero exit)" "[ '$JOIN_RC' -ne 0 ] && grep -q 'too many wrong tries: nothing was approved' /tmp/e2e-join-team-d.out"
check "after three wrong tries nothing is added" "[ '$JOIN_RC' -ne 0 ] && ! is_member team-a dee"
tp team-d team forget "$TEAM_ID" >/dev/null 2>&1 || true

echo "--- (4) two joiners on one open invite, two admins approve different ones"
team_invite team-a anyone writer --space main
SHARED=$LINK
tspread team-a team-b
tp team-c team forget "$TEAM_ID" >/dev/null 2>&1 || true
tp team-d team forget "$TEAM_ID" >/dev/null 2>&1 || true
team_join_start team-c "$SHARED"
team_join_start team-d "$SHARED"
team_approve team-a team-c cy
team_approve team-b team-d dee
team_join_end team-c; RC_C=$JOIN_RC
team_join_end team-d; RC_D=$JOIN_RC
tspread team-a team-b team-c team-d team-a team-b
CIN=no; DIN=no; is_member team-a cy && CIN=yes; is_member team-a dee && DIN=yes
echo "after the sync: cy $CIN, dee $DIN"
check "exactly one of the two joiners is a member on a" "[ '$CIN$DIN' = yesno ] || [ '$CIN$DIN' = noyes ]"
check "b agrees with a on who won" "[ \"\$(is_member team-b cy && echo yes || echo no)\" = $CIN ] && [ \"\$(is_member team-b dee && echo yes || echo no)\" = $DIN ]"
if [ "$CIN" = yes ]; then LOSER=team-d; LNAME=dee; else LOSER=team-c; LNAME=cy; fi
show "the loser's verdict" tp "$LOSER" team status --json
check "the loser is not shown as a member of a team" "! is_member team-a $LNAME"
echo "--- the loser is re-invited and joins"
tp "$LOSER" team forget "$TEAM_ID" >/dev/null 2>&1 || true
team_invite team-a "$LNAME" writer --space main
team_join "$LOSER" "$LINK" team-a "$LNAME"
tspread team-a team-b team-c team-d
check "both are members now" "is_member team-a cy && is_member team-a dee"

echo "--- (5) the screen check, both directions (c and d leave first: fresh machines for the joins)"
tp team-c team forget "$TEAM_ID" >/dev/null 2>&1 || true
tp team-d team forget "$TEAM_ID" >/dev/null 2>&1 || true
tspread team-a team-b
team_invite team-a ed writer --space main
SCREEN=$LINK
JOIN_ENV=SSHUB_E2E_JOIN_SCREEN=0; team_join_start team-d "$SCREEN"; JOIN_ENV=
team_approve team-a team-d ed
check "the approver aborts with the screen text" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_ERR\$LAST_OUT\" | grep -q \"Can't join: the other computer did not confirm that its screen was checked\""
team_join_end team-d
check "ed is not a member" "! is_member team-a ed"
tp team-d team forget "$TEAM_ID" >/dev/null 2>&1 || true
team_invite team-a ed writer --space main
team_join_start team-d "$LINK"
APPROVE_ENV=SSHUB_E2E_JOIN_SCREEN=0 team_approve team-a team-d ed; APPROVE_ENV=
team_join_end team-d
check "the joiner aborts with the screen text and ed is not a member" "[ '$JOIN_RC' -ne 0 ] && grep -q \"did not confirm that its screen was checked\" /tmp/e2e-join-team-d.out && ! is_member team-a ed"

echo "--- (6) a stranger in the slot"
team_invite team-a fay writer --space main
SLOT=$LINK
team_join_start team-c "$SLOT"
sleep 4
team_join_start team-d "$SLOT"
team_join_end team-d
check "the second joiner of the same link does not take the slot" "[ '$JOIN_RC' -ne 0 ]"
team_approve team-a team-c fay
check "the first joiner is approved" "[ '$LAST_RC' -eq 0 ]"
team_join_end team-c
check "the first joiner joined" "[ '$JOIN_RC' -eq 0 ] && is_member team-a fay"

team_view
finish "$NAME"
