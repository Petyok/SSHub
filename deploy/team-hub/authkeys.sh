#!/bin/sh
# sshd AuthorizedKeysCommand for the team Hub: prints the ONE rendered file and nothing else.
# Root-owned (installed as /usr/local/bin/sshub-team-authkeys), runs as user "hub", never opens SQLite.
# The renderer (sshub, src/team/authkeys.rs) is the only writer of the file. This script is a second
# line: it prints only lines that match one of the four templates of the plan (3.10) and drops the rest,
# so a damaged or tampered file can never grant an option beyond `restrict,command=...`.
#   sshub-team-authkeys %u          print the lint-clean lines (only for the user "hub")
#   sshub-team-authkeys --selftest  shell test of the lint, exit 0 when it holds
set -eu

FILE="${SSHUB_TEAM_AUTHKEYS:-/home/hub/.local/share/sshub/team-hub/authorized_keys.rendered}"

BLOB='ssh-ed25519 [A-Za-z0-9+/]{68}'
ID='[0-9a-f]{16}'
RE_MEMBER="^restrict,command=\"sshub team-serve --device $ID\" $BLOB\$"
RE_INVITE="^restrict,command=\"sshub team-serve --invite $ID\" $BLOB\$"
RE_GOODBYE="^restrict,command=\"sshub team-goodbye --device $ID\" $BLOB\$"
RE_CLAIM="^restrict,command=\"sshub team-claim-serve( --restore)?\" $BLOB\$"

# stdin -> stdout, only lines that match exactly one template. grep exits 1 on no match: not an error.
lint() {
    grep -a -E -e "$RE_MEMBER" -e "$RE_INVITE" -e "$RE_GOODBYE" -e "$RE_CLAIM" || true
}

selftest() {
    b=$(printf '%068d' 0 | tr 0 A)
    short=$(printf '%067d' 0 | tr 0 A)
    d=0123456789abcdef
    good=$(printf '%s\n' \
        "restrict,command=\"sshub team-serve --device $d\" ssh-ed25519 $b" \
        "restrict,command=\"sshub team-serve --invite $d\" ssh-ed25519 $b" \
        "restrict,command=\"sshub team-goodbye --device $d\" ssh-ed25519 $b" \
        "restrict,command=\"sshub team-claim-serve\" ssh-ed25519 $b" \
        "restrict,command=\"sshub team-claim-serve --restore\" ssh-ed25519 $b")
    bad=$(printf '%s\n' \
        "# comment" \
        "" \
        "ssh-ed25519 $b" \
        "restrict,pty,command=\"sshub team-serve --device $d\" ssh-ed25519 $b" \
        "command=\"sshub team-serve --device $d\" ssh-ed25519 $b" \
        "restrict,command=\"sshub team-serve --device 0123456789abcde\" ssh-ed25519 $b" \
        "restrict,command=\"sshub team-serve --device 0123456789ABCDEF\" ssh-ed25519 $b" \
        "restrict,command=\"sshub team-serve --device $d\" ssh-ed25519 $short" \
        "restrict,command=\"sshub team-serve --device $d\" ssh-ed25519 ${b}A" \
        "restrict,command=\"sshub team-serve --device $d\" ssh-rsa $b" \
        "restrict,command=\"sshub team-serve --device $d\" ssh-ed25519 $b trailing" \
        "restrict,command=\"sshub team-serve --device $d --x\" ssh-ed25519 $b" \
        "restrict,command=\"sshub team-serve --invite $d --device $d\" ssh-ed25519 $b" \
        "restrict,command=\"sshub team-claim-serve --other\" ssh-ed25519 $b" \
        "restrict,command=\"sshub team-claim-serve\",no-pty ssh-ed25519 $b" \
        "restrict,command=\"sh -c id\" ssh-ed25519 $b")
    got=$(printf '%s\n%s\n' "$bad" "$good" | lint)
    [ "$got" = "$good" ] || { echo "selftest FAILED: lint output differs" >&2; exit 1; }
    # a carriage return inside a line must not slip past the anchors
    cr=$(printf 'restrict,command="sshub team-serve --device %s" ssh-ed25519 %s\r' "$d" "$b")
    [ -z "$(printf '%s\n' "$cr" | lint)" ] || { echo "selftest FAILED: CR line passed" >&2; exit 1; }
    echo "selftest ok"
}

if [ "${1:-}" = "--selftest" ]; then
    selftest
    exit 0
fi

# Only the account the container has; any other name gets no keys.
[ "${1:-}" = "hub" ] || exit 0
[ -f "$FILE" ] || exit 0
lint < "$FILE"
