#!/bin/sh
# timeout: 3600
# 103e [G]: ownership (design 4.3, plan 4.2, 3.15 item 1). a (owner), b, c, d (admins). (1) a hands the team to b with the direct
# `team owner-transfer <member>`: b is the owner and a an admin on every device. (2) a (now an admin) proposes taking ownership back with
# `--propose`; the owner b cancels with `--cancel` (an owner device signs it) before the other admins confirm: c's and d's confirms of the
# cancelled proposal change nothing and b is still the owner. (3) a proposes again; c and d confirm (a strict majority of the other
# admins) while the owner b is offline: after the sync a is the owner and b an admin. No clock is involved anywhere.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=103e-team-owner-transfer
team_require "$NAME"

reset_team
hub_init
team_create team-a acme small
for who in "team-b bea admin" "team-c cy admin" "team-d dee admin"; do
  set -- $who
  team_invite team-a "$2" "$3" --space main
  team_join "$1" "$LINK" team-a "$2"
done
tspread team-a team-b team-c team-d team-a
OWN=$(tp team-a team members --json | pjq -r '[.[] | select(.role=="owner") | .member_name][0]')
AMEM=$(tp team-a team members --json | pjq -r '[.[] | select(.role=="owner") | .member][0]')
BMEM=$(member_id team-a bea)
echo "the owner is called $OWN"

echo "--- (1) the owner hands the team to b"
show "team-a team owner-transfer b" tp team-a team owner-transfer "$BMEM"
check "the transfer is signed" "[ '$LAST_RC' -eq 0 ]"
tspread team-a team-b team-c team-d team-a
for p in team-a team-b team-c team-d; do
  check "$p: b is the owner and $OWN an admin" "[ \"\$(member_role $p bea)\" = owner ] && [ \"\$(member_role $p $OWN)\" = admin ]"
done

echo "--- (2) a, c and d propose and c, d confirm while the owner is away; the owner then cancels them all and stays the owner"
# a cancel is valid iff its seq is above the owner_seen_seq of the proposal (design 4.3), whatever the confirms state and whenever it arrives,
# so the cancels land after the proposals; each admin signs his OWN propose and his OWN confirm (3.15 item 1)
showj "team-a proposes to become owner" tp team-a team owner-transfer --propose "$AMEM" --json
PROP=$(pf "$LAST_OUT" op)
check "a proposal op exists" "[ -n '$PROP' ] && [ \"\${#PROP}\" -eq 64 ]"
showj "team-c proposes" tp team-c team owner-transfer --propose "$AMEM" --json
PC=$(pf "$LAST_OUT" op)
showj "team-c confirms its own proposal" tp team-c team owner-transfer --confirm "$PC" --json
showj "team-d proposes" tp team-d team owner-transfer --propose "$AMEM" --json
PD=$(pf "$LAST_OUT" op)
showj "team-d confirms its own proposal, by the 8-character prefix" tp team-d team owner-transfer --confirm "$(printf '%s' "$PD" | cut -c1-8)" --json
tspread team-a team-c team-d team-a
tspread team-b team-a
for pr in "$PROP" "$PC" "$PD"; do
  showj "team-b (the owner) cancels $(printf '%s' "$pr" | cut -c1-8)" tp team-b team owner-transfer --cancel "$pr" --json
  check "the cancel is signed" "[ '$LAST_RC' -eq 0 ]"
done
tspread team-b team-a team-c team-d team-b
for p in team-a team-b team-c team-d; do
  check "$p: b is the owner after the cancels" "[ \"\$(member_role $p bea)\" = owner ]"
done

echo "--- (3) a proposes again, c and d confirm while the owner is offline"
showj "team-a proposes again" tp team-a team owner-transfer --propose "$AMEM" --json
PROP2=$(pf "$LAST_OUT" op)
check "a new proposal op exists" "[ -n '$PROP2' ] && [ '$PROP2' != '$PROP' ]"
tspread team-a team-c team-d
showj "team-c proposes" tp team-c team owner-transfer --propose "$AMEM" --json
PC2=$(pf "$LAST_OUT" op)
showj "team-c confirms its own proposal" tp team-c team owner-transfer --confirm "$PC2" --json
check "c's confirm is signed" "[ '$LAST_RC' -eq 0 ]"
showj "team-d proposes" tp team-d team owner-transfer --propose "$AMEM" --json
PD2=$(pf "$LAST_OUT" op)
showj "team-d confirms its own proposal" tp team-d team owner-transfer --confirm "$PD2" --json
check "d's confirm is signed" "[ '$LAST_RC' -eq 0 ]"
tspread team-c team-d team-a team-b
for p in team-a team-b team-c team-d; do
  check "$p: a is the owner and b an admin" "[ \"\$(member_role $p $OWN)\" = owner ] && [ \"\$(member_role $p bea)\" = admin ]"
done

team_view
finish "$NAME"
