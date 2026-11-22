#!/bin/sh
# timeout: 1500
# 107b [G]: the claim pins the Hub (design 6). After `team create` a member trusts only the host-key fingerprint of the claim. If the Hub's
# SSH host key is replaced (a man in the middle or an unannounced rebuild) every round of every member FAILS and nothing is merged or sent:
# `team status` is not up to date, no new host arrives, no data leaves. Put back, rounds work again. The Hub's key file is written by root
# in the container (a stand-in for the attacker), then sshd is signalled to reload it.
. "$E2E_DIR/lib.sh"
. "$E2E_DIR/lib-creds.sh"
. "$E2E_DIR/lib-team.sh"
NAME=107b-claim-pin
team_require "$NAME"

KEYF='/home/hub/.local/share/sshub/team-hub/ssh-host-keys/ssh_host_ed25519_key'
hub_root() { $C exec -T -u root team-hub sh -c "$*"; }

reset_team
hub_init
team_create team-a acme
team_invite team-a bea writer --space main
team_join team-b "$LINK" team-a bea
tspread team-a team-b
show "b's status with the right key" tp team-b team status --json
expect "b is up to date" "$LAST_OUT" '.verdict == "up_to_date"'

echo "--- the Hub's host key is replaced"
check "the real key is kept aside" "hub_root 'cp -p $KEYF /tmp/real-key && cp -p $KEYF.pub /tmp/real-key.pub'"
check "a different key takes its place" "hub_root 'rm -f $KEYF $KEYF.pub && ssh-keygen -q -t ed25519 -N \"\" -f $KEYF && chown hub:hub $KEYF $KEYF.pub && pkill -HUP -x sshd'"
sleep 2
check "a publishes a new host" "tp team-a host add --name mitm1 --address mitm1.internal && tp team-a team publish mitm1 --space main || true"
tsync team-a
show "a's status" tp team-a team status --json
check "a is not told it is up to date (the pinned fingerprint does not match)" "! printf '%s' \"\$LAST_OUT\" | pjq -e '.verdict == \"up_to_date\"' >/dev/null"
tsync team-b
check "b does not receive the new host" "! tp team-b host list 2>&1 | grep -q mitm1"
check "the Hub received nothing from a (no mitm1 op)" "[ \"\$(hsq share-$SPACE_ID \"SELECT count(*) FROM sync_ops WHERE kind='HostUpsert'\")\" = 0 ]"

echo "--- the real key is put back"
check "the real key returns" "hub_root 'cp -p /tmp/real-key $KEYF && cp -p /tmp/real-key.pub $KEYF.pub && chown hub:hub $KEYF $KEYF.pub && pkill -HUP -x sshd'"
sleep 2
tspread team-a team-b team-a
show "b's status" tp team-b team status --json
expect "b is up to date again" "$LAST_OUT" '.verdict == "up_to_date"'
check "b receives mitm1 now" "tp team-b host list 2>&1 | grep -q mitm1"

team_view
finish "$NAME"
