#!/bin/sh
# timeout: 3600
# 103f [G]: the recovery phrase (design 4.3 and 4.6, plan 3.14 item 1, 3.15 items 2a/2b). The owner saves a phrase at creation (on a pty).
# (1) A recovery registered by a device that is later cut dies with it: b registers a phrase (`team recovery new`, its card is printed), the live
# owner device a removes b, and b's phrase no longer works. (2) The only owner laptop (team-a) is lost: the owner uses the phrase on a new machine
# (`team-d`, `team recovery use`, ids from the card data, the phrase typed on a pty) with NO admin and NO SAS and cuts the lost laptop with --cut.
# Another admin (c) is present, so the recovered device holds writer and the owner role stays held (plan 3.15 / design 4.3); the lost laptop, which
# never runs a reject, reports `removed` on its next contact; the phrase was burned (`--no-new-phrase`), so a second use is refused. (3) `team recovery
# new` without a tty is refused with the contract text. (4) The solo case: the only device of a solo team is lost; a fresh machine recovers with --cut and gets
# the owner role, the space and its hosts back by itself, and the old device reports removed. Devices: team-a is the owner's only device and the one that gets lost; team-b and team-c are
# admins (preset small, k = 1: the two-admin cap applies to company teams only; 103c builds three admins the same way); team-d is the new machine.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=103f-team-recovery
team_require "$NAME"

reset_team
hub_init
tty_create team-a acme small   # preset small (k = 1): the Stage 1 cap of two admin-or-owner members is a company-team (k = 2) rule, so owner + b + c is allowed here
PHR_A=$PHRASE_WORDS
OMEM=$(tp team-a team members --json | pjq -r '[.[] | select(.role=="owner") | .member][0]')
ODEV=$(tp team-a team members --json | pjq -r '[.[] | select(.role=="owner") | .device][0]')
ONAME=$(tp team-a team members --json | pjq -r '[.[] | select(.role=="owner") | .member_name][0]')
add_host team-a keep1
check "team-a publishes keep1" "tp team-a team publish keep1 --space main"
team_invite team-a bea admin --space main
team_join team-b "$LINK" team-a bea
team_invite team-a cy admin --space main
team_join team-c "$LINK" team-a cy
tspread team-a team-b team-c team-a
ARGS=$(recovery_args team-a "$OMEM")

echo "--- (1) a recovery registered by a device that is cut dies with it"
tty_phrase team-b "team recovery new --json"
PHR_B=$PHRASE_WORDS
CARD_B=$(card_of "$LAST_OUT")
check "b saved a phrase and printed its card" "[ \"\$(printf '%s' '$PHR_B' | wc -w)\" -eq 6 ] && [ -n '$CARD_B' ]"
tspread team-b team-a team-c team-a
BMEM=$(member_id team-a bea)
show "the live owner device (team-a) removes b" tp team-a team remove "$BMEM" --yes
check "the removal is signed" "[ '$LAST_RC' -eq 0 ]"
tspread team-a team-c team-b team-a
tp team-b team forget "$TEAM_ID" >/dev/null 2>&1 || true
show "team-b (a fresh machine now) tries b's phrase with b's card" tty_use team-b "team recovery use --card $CARD_B --no-new-phrase --json" "$PHR_B"
check "b's phrase died with b's device: refused" "[ '$LAST_RC' -ne 0 ]"

echo "--- (2) the only owner laptop (team-a) is lost: team-d has nothing but the phrase and the public ids"
show "team-d team recovery use (phrase typed on a pty)" tty_use team-d "team recovery use $ARGS --cut $ODEV --no-new-phrase --json" "$PHR_A"
check "the recovery succeeded without an admin or SAS" "[ '$LAST_RC' -eq 0 ]"
check "it reports the cut of the lost device and no new phrase" "printf '%s' \"\$LAST_OUT\" | grep -q '\"new_phrase\": *\"none\"' && printf '%s' \"\$LAST_OUT\" | grep -q '$ODEV'"
NDEV=$(printf '%s' "$LAST_OUT" | grep -o '"device": *"[0-9a-f]\{16\}"' | sed -n 1p | grep -o '[0-9a-f]\{16\}')
check "the recovery printed the new device id" "[ -n '$NDEV' ] && [ '$NDEV' != '$ODEV' ]"
tspread team-d team-c team-d
show "team-d status text before it is given a space" tp team-d team status
check "d is told it is in no space yet" "printf '%s' \"\$LAST_OUT\" | grep -q 'This device is not in any space yet.'"
check "d holds writer (the owner role stays held while another admin is present)" "[ \"\$(member_role team-d $ONAME)\" = writer ]"
showj "admin c gives d's device the spaces" tp team-c team space add-device "$NDEV" --json
check "the space grant is signed" "[ '$LAST_RC' -eq 0 ]"
tspread team-c team-d team-c team-d
check "d syncs and lists keep1" "tp team-d host list 2>&1 | grep -q keep1"
show "team-d status (the recovered device)" tp team-d team status --json
expect "d holds writer: the owner role is held (JSON)" "$LAST_OUT" '.team.role == "writer"'
show "team-d status text" tp team-d team status
check "d's text says the owner role is held" "printf '%s' \"\$LAST_OUT\" | grep -q 'role is held until another admin confirms it; that comes with a newer sshub. You can work as a writer meanwhile.'"
tsync team-a
show "the lost laptop's next contact (it never runs a reject)" tp team-a team status --json
expect "the lost device is refused: removed" "$LAST_OUT" '.verdict == "removed"'
show "the lost laptop's status text" tp team-a team status
check "it says this device was cut by a recovery, and how to reject" "printf '%s' \"\$LAST_OUT\" | grep -q 'This device was cut by a recovery on' && printf '%s' \"\$LAST_OUT\" | grep -q 'If you did not do this, run sshub team recovery reject.'"
tp team-b team forget "$TEAM_ID" >/dev/null 2>&1 || true
show "the used phrase on team-b" tty_use team-b "team recovery use $ARGS --no-new-phrase --json" "$PHR_A"
check "the burned phrase is refused" "[ '$LAST_RC' -ne 0 ]"

echo "--- (3) no phrase without a terminal"
showj "team-d team recovery new without a tty" tp team-d team recovery new
check "refused with the contract text" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_ERR\" | grep -q \"Can't save a recovery phrase: it is shown only on a terminal. Run it in a terminal.\""
showj "team-b team recovery use without a tty" tp team-b team recovery use $ARGS
check "refused with the contract text" "[ '$LAST_RC' -eq 1 ] && printf '%s' \"\$LAST_ERR\" | grep -q \"Can't recover: the phrase is read only on a terminal. Run it in a terminal.\""

# Part (4) waits on the maintainer's question Q8 (solo recovery); it is not part of the gate until Q8 is answered: SOLO_RECOVERY=1 turns it on.
if [ "${SOLO_RECOVERY:-}" = 1 ]; then
echo "--- (4) the common case: a solo team, the only device is lost, the owner gets everything back by himself"
reset_team
hub_init
tty_create team-a solo1team solo
PHR4=$PHRASE_WORDS
OMEM4=$(tp team-a team members --json | pjq -r '[.[] | select(.role=="owner") | .member][0]')
ODEV4=$(tp team-a team members --json | pjq -r '[.[] | select(.role=="owner") | .device][0]')
ONAME4=$(tp team-a team members --json | pjq -r '[.[] | select(.role=="owner") | .member_name][0]')
add_host team-a solohost
check "team-a publishes solohost into the only space" "tp team-a team publish solohost --space main"
ARGS4=$(recovery_args team-a "$OMEM4")
# team-a is lost from here: it is not used again until the last check
show "team-d team recovery use (a fresh machine, the phrase typed on a pty)" tty_use team-d "team recovery use $ARGS4 --cut $ODEV4 --no-new-phrase --json" "$PHR4"
check "the solo recovery succeeded" "[ '$LAST_RC' -eq 0 ]"
tsync team-d
show "team-d status (JSON)" tp team-d team status --json
expect "d is the owner at once (nobody to hold the role)" "$LAST_OUT" '.team.role == "owner" and .verdict == "up_to_date"'
show "team-d status text" tp team-d team status
check "no held-role line and no 'not in any space' notice" "! printf '%s' \"\$LAST_OUT\" | grep -q -e 'is held until another admin' -e 'not in any space'"
show "team-d host list (nobody ran add-device)" tp team-d host list
check "d lists solohost" "printf '%s' \"\$LAST_OUT\" | grep -q solohost"
tsync team-a
show "the old device syncs" tp team-a team status --json
expect "the old device reports removed" "$LAST_OUT" '.verdict == "removed"'
else
  echo "(part (4), the solo recovery, is off: waiting on Q8; set SOLO_RECOVERY=1 to run it)"
fi

team_view
finish "$NAME"
