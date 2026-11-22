#!/bin/sh
# timeout: 2400
# 104b: a late cut re-settles a subtree (design 4.4 cascade). a (owner) and b (admin) in acme. b invites c and approves c's join and
# the Hub applies both. Only afterwards does a's removal of b reach the Hub; its position is below those ops (a's view of b ended before
# the approval, because a did not sync in between). b's approval is above the cut: void, so c's admission is void and c is cut with it:
# on a, b and the Hub c is not a member, c's verdict is removed, and b's own later ops are void.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=104b-team-late-cut-cascade
team_require "$NAME"

reset_team
hub_init
team_create team-a acme small
team_invite team-a bea admin --space main
team_join team-b "$LINK" team-a bea
tspread team-a team-b team-a
BMEM=$(member_id team-a bea)

echo "--- b admits c while a is not looking"
team_invite team-b cy writer --space main
team_join team-c "$LINK" team-b cy
tsync team-b; tsync team-c
check "the Hub has both admissions applied (b's and c's)" "[ \"\$(hsq roster \"SELECT count(*) FROM sync_ops WHERE kind LIKE '%MemberAdd%' AND state='applied'\")\" -ge 2 ]"

echo "--- a, which never saw that, removes b; the cut arrives late"
show "team-a team remove b" tp team-a team remove "$BMEM" --yes --confirm-stale
check "the removal is signed" "[ '$LAST_RC' -eq 0 ]"
tspread team-a team-c team-b team-a
for p in team-a; do
  check "$p: b is cut and c is not a member (the admission was b's, above the cut)" "! is_member $p bea && ! is_member $p cy"
done
tsync team-c
show "team-c team status" tp team-c team status --json
expect "c's verdict is removed" "$LAST_OUT" '.verdict == "removed"'
state=$(hsq roster "SELECT group_concat(state||'|'||coalesce(reason,''), ';') FROM sync_ops WHERE kind LIKE '%MemberAdd%'")
echo "the Hub's MemberAdd ops: $state"
check "the Hub stores c's admission void" "printf '%s' '$state' | grep -q 'void|team-void:'"

team_view
finish "$NAME"
