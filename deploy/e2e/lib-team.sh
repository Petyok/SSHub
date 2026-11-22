# Helpers for the Team Hub scenarios (1xx, SSHub #81 Stage 1). Sourced after lib.sh, never run.
# Written against the Stage 1 contract (verbs, --json shapes, refusal texts, the
# forger `team-forge key|sign|ingest-op`, `team-hub init --address`). Where even that is silent the assumption is a comment marked
# ASSUMES: so a wrong guess is a one-line fix here and not in 29 scenarios.
#
# Stack (compose profile `team`, run.sh enables it): team-hub (the real Hub image, one unix account `hub`, sshd 2222),
# team-a .. team-d (the peer image built with team-test-forger, ordinary peers otherwise).

TEAMPEERS=${TEAM_PEERS:-"team-a team-b team-c team-d"}
HUBADDR=team-hub:2222
# the Hub's profile root is its volume (3.10); a team database lives at <root>/teams/<team>/{roster.db,share-<id>.db}
TROOT='$HOME/.local/share/sshub'

# A team scenario on a run without the team stack tests nothing: it says SKIP (counted as not passed) and ends.
# Usage (first line of every 1xx scenario, after sourcing): team_require NAME
team_require() {
  [ "${TEAM:-0}" = 1 ] && return 0
  skeleton "$1" "the team scenario ran without the team stack" "deploy/team-hub on the branch under test (run.sh enables the compose profile team)"
  exit 0
}

# sshub as the default profile on a team peer; headless team verbs resolve before the profile is opened (3.12).
tp() { p=$1; shift; peer "$p" $SSHUB "$@"; }
# the same with the e2e clock moved by SECS (hook SSHUB_E2E_CLOCK_OFFSET_SECS, e2e image only; scenario 103h)
tpc() { p=$1; secs=$2; shift 2; peer "$p" env SSHUB_E2E_CLOCK_OFFSET_SECS="$secs" $SSHUB "$@"; }
# a command in the Hub container as its one unix account. The Hub runs in compat mode (SSHUB_DATA_DIR, 3.14 item 8): never --profile.
thub() { $C exec -T -u hub team-hub "$@"; }
thub2() { $C exec -T -u hub team-hub2 "$@"; }
# a shell snippet on a team peer / on the Hub
tsh() { p=$1; shift; $C exec -T "$p" sh -c "$*"; }
hubsh() { $C exec -T -u hub team-hub sh -c "$*"; }
hub2sh() { $C exec -T -u hub team-hub2 sh -c "$*"; }

# Read-only SQL against a team database of peer $1: tsq PEER roster|share-<id> 'SQL'. Team DBs are plain sqlite files (3.9).
# $2 selects the database by file stem; the single team directory of the scenario is found by find (one team per scenario unless stated).
tsq() { p=$1; db=$2; shift 2; peer "$p" sh -c 'sqlite3 "$(find "$HOME/.local/share/sshub" -path "*/teams/*" -name "$1.db" | head -n1)" "$2"' sh "$db" "$*"; }
# The Hub image has no sqlite3: the team directory of a Hub is copied (tar, with -wal/-shm) into team-d and queried there, read-only in effect.
hubcopy() { $C exec -T -u hub "$1" sh -c 'cd "$HOME/.local/share/sshub/teams" 2>/dev/null && tar -cf - .' | $C exec -T team-d sh -c "rm -rf /tmp/hubdb-$1 && mkdir -p /tmp/hubdb-$1 && tar -C /tmp/hubdb-$1 -xf - 2>/dev/null"; }
hubq() {
  h=$1; db=$2; shift 2; hubcopy "$h"
  hq=$($C exec -T team-d sh -c 'sqlite3 "$(find "/tmp/hubdb-$3" -name "$1.db" | head -n1)" "$2"' sh "$db" "$*" "$h")
  # a copy taken while the Hub writes can miss the newest rows: one retry on an empty answer
  [ -n "$hq" ] || { sleep 3; hubcopy "$h"; hq=$($C exec -T team-d sh -c 'sqlite3 "$(find "/tmp/hubdb-$3" -name "$1.db" | head -n1)" "$2"' sh "$db" "$*" "$h"); }
  printf '%s\n' "$hq"
}
h2sq() { db=$1; shift; hubq team-hub2 "$db" "$*"; }
hsq() { db=$1; shift; hubq team-hub "$db" "$*"; }

# Every scenario starts from nothing: no profile on any team peer, and each Hub's state removed except its SSH host key (sshd keeps
# running on it; a new key would change the fingerprint the claim carries). The second Hub (team-hub2, 107c/107d/108) is reset too.
reset_team() {
  $C up -d --no-build team-hub team-hub2 >/dev/null 2>&1 || $C start team-hub team-hub2 >/dev/null 2>&1 || true   # a scenario may leave a Hub stopped
  for p in $TEAMPEERS; do
    psh "$p" 'rm -rf "$HOME/.config/sshub" "$HOME/.local/share/sshub" /tmp/e2e-*'
  done
  for h in team-hub team-hub2; do
    $C exec -T -u hub "$h" sh -c 'cd "$HOME/.local/share/sshub" 2>/dev/null && rm -rf teams team-hub/device.key team-hub/claim.hash team-hub/claim.restore team-hub/e2e-hooks.env team-hub/authorized_keys.rendered team-hub/authorized_keys.rendered.gen team-hub/goodbye team-hub/relay' || true
  done
}

# show for verbs with --json: LAST_OUT is stdout only (the JSON), stderr (warnings, refusals) is printed and kept in LAST_ERR.
showj() {
  label=$1; shift
  echo "--- $label"
  out=$("$@" 2>/tmp/e2e-showj.err); rc=$?
  LAST_ERR=$(cat /tmp/e2e-showj.err)
  printf '%s\n' "$out" | sed 's/^/    | /'
  [ -z "$LAST_ERR" ] || printf '%s\n' "$LAST_ERR" | sed 's/^/    ! /'
  echo "    (exit $rc)"
  LAST_OUT=$out; LAST_RC=$rc
}

# The Hub's one-time claim string (`team-hub init --address`, 3.14 item 7). Sets CLAIM and HUB_FP. $1 = hub service (default team-hub),
# $2 = address, a 3rd argument (any text) = `--restore` (a Hub that is rebuilt from an exported roster).
hub_init() {
  hs=${1:-team-hub}; addr=${2:-$HUBADDR}; ex="$C exec -T -u hub $hs"
  rs=""; [ -z "${3:-}" ] || rs="--restore --genesis $(genesis_of team-a)"
  showj "the Hub $hs prints its claim" $ex sshub team-hub init --address "$addr" $rs --json
  CLAIM=$(pf "$LAST_OUT" claim); HUB_FP=$(pf "$LAST_OUT" hub_fp)
  check "the Hub printed a claim string and its fingerprint" "case '$CLAIM' in sshub-claim:1:*) [ -n '$HUB_FP' ] ;; *) false ;; esac"
}

# `team create` on peer $1: name $2, preset $3 (default small). Sets TEAM_ID and SPACE_ID. Uses CLAIM.
# Without a tty no phrase is offered: exit 0, the one-time warning on stderr and "recovery":"skipped" in the JSON (3.14 item 1).
team_create() {
  p=$1; name=$2; preset=${3:-small}
  showj "$p team create $name ($preset)" tp "$p" team create "$name" --hub "$HUBADDR" --claim "$CLAIM" --preset "$preset" --json
  TEAM_ID=$(pf "$LAST_OUT" team); SPACE_ID=$(pf "$LAST_OUT" space)
  check "$p created $name with a space" "[ '$LAST_RC' -eq 0 ] && [ -n '$TEAM_ID' ] && [ -n '$SPACE_ID' ]"
  check "no recovery phrase was saved: warning and json say so" "[ \"\$(pf '$LAST_OUT' recovery)\" = skipped ] && printf '%s' \"\$LAST_ERR\" | grep -q 'No recovery phrase was saved'"
}

# An invite on peer $1 for LABEL with ROLE and optional --space args; sets LINK (and INVITE_ID).
team_invite() {
  p=$1; label=$2; role=$3; shift 3
  showj "$p team invite $label ($role)" tp "$p" team invite "$label" --role "$role" "$@" --json
  LINK=$(pf "$LAST_OUT" link); INVITE_ID=$(pf "$LAST_OUT" invite)
  check "the invite for $label is a link" "case '$LINK' in sshub-invite:1:*) true ;; *) false ;; esac"
}

# ---- joins (3.12): the joiner shows its four words only after an admin session attaches (`team approve` on a terminal connects first, then asks
# `Name for this member:` and `The four words from the other computer:`). So: start the joiner, run `team approve` under a pty (expect),
# read the joiner's words event from its output file, hand the words to the approver through a file in its container, wait for both.
# team_join_start JOINER LINK: the joiner's `team join` runs in the background (extra env words in JOIN_ENV); output in /tmp/e2e-join-JOINER.out
# of the GPU host (like scenario 60); no waiting.
team_join_start() {
  j=$1; link=$2
  out=/tmp/e2e-join-$j.out
  rm -f "$out"
  $C exec -T "$j" env $JOIN_ENV $SSHUB team join "$link" --json > "$out" 2>&1 &
  echo $! > /tmp/e2e-joinpid-$j
}
# joiner_words JOINER [APPROVER-PID]: waits for the words event of that joiner (up to 120 s, stops early when the joiner ended without one or
# the approver pid is gone); sets JOIN_WORDS (empty when none).
joiner_words() {
  j=$1; ap=${2:-}; JOIN_WORDS=""; i=0
  while [ -z "$JOIN_WORDS" ] && [ "$i" -lt 60 ]; do
    i=$((i + 1)); sleep 2
    JOIN_WORDS=$(pjq -r 'select(.event=="words") | .words' < "/tmp/e2e-join-$j.out" 2>/dev/null | sed -n 1p)
    kill -0 "$(cat /tmp/e2e-joinpid-$j)" 2>/dev/null || break
    [ -z "$ap" ] || kill -0 "$ap" 2>/dev/null || break
  done
  [ -n "$JOIN_WORDS" ] || JOIN_WORDS=$(pjq -r 'select(.event=="words") | .words' < "/tmp/e2e-join-$j.out" 2>/dev/null | sed -n 1p)
  echo "words shown by $j: ${JOIN_WORDS:-none}"
}
# team_approve ADMIN JOINER LABEL [WORDS]: `team approve --json` on a pty on ADMIN; types LABEL, then WORDS (default: what JOINER shows).
# Extra env words for the approver in APPROVE_ENV (clock offset, hooks), extra argv in APPROVE_ARGS. Sets JOIN_WORDS, LAST_RC, and LAST_OUT =
# LAST_ERR = the whole terminal transcript without CRs (JSON line, refusal text; the prompts are in it too).
team_approve() {
  a=$1; j=$2; label=$3; typed=${4:-}
  for attempt in 1 2 3 4 5 6; do
    _approve_once "$a" "$j" "$label" "$typed"
    # the joiner may not have reached the Hub yet: retry only while it has shown no words and still runs
    case "$LAST_OUT" in *"no one is waiting"*) ;; *) break ;; esac
    [ -z "$JOIN_WORDS" ] && kill -0 "$(cat /tmp/e2e-joinpid-$j)" 2>/dev/null || break
    sleep 5
  done
}
_approve_once() {
  a=$1; j=$2; label=$3; typed=$4
  $C exec -T "$a" rm -f /tmp/e2e-words
  ( $C exec -T "$a" expect -c "
      set timeout 150
      spawn env $APPROVE_ENV $SSHUB team approve $APPROVE_ARGS --json
      expect {
        -re {Which one} { send \"$INVITE_ID\r\"; exp_continue }
        -re {Name for this member} { send \"$label\r\"; exp_continue }
        -re {four words} {
          set w {}
          for {set i 0} {\$i < 130} {incr i} {
            if {[file exists /tmp/e2e-words]} { set f [open /tmp/e2e-words]; set w [string trim [read \$f]]; close \$f; break }
            after 1000
          }
          send \"\$w\r\"; exp_continue
        }
        eof {}
        timeout { exit 3 }
      }
      catch wait r
      exit [lindex \$r 3]
    " > /tmp/e2e-approve-$a.out 2>&1 ) &
  apid=$!
  joiner_words "$j" "$apid"
  w=${typed:-$JOIN_WORDS}
  [ -z "$w" ] || $C exec -T "$a" sh -c "printf '%s' '$w' > /tmp/e2e-words"
  wait "$apid"; LAST_RC=$?
  LAST_OUT=$(tr -d '\r' < /tmp/e2e-approve-$a.out); LAST_ERR=$LAST_OUT
  echo "--- $a team approve $label (pty, exit $LAST_RC)"; printf '%s\n' "$LAST_OUT" | sed 's/^/    | /'
}
# team_join_end JOINER: waits for that `team join` and prints its output; sets JOIN_RC.
team_join_end() {
  j=$1
  wait "$(cat /tmp/e2e-joinpid-$j)"; JOIN_RC=$?
  echo "--- $j team join (exit $JOIN_RC):"; sed 's/^/    | /' /tmp/e2e-join-$j.out
}
# Join as in the product: joiner $1 takes LINK $2, approver $3 approves it under LABEL $4 (counts its own failures).
team_join() {
  j=$1; link=$2; a=$3; label=$4
  team_join_start "$j" "$link"
  team_approve "$a" "$j" "$label"
  check "$j showed four words to read out" "[ \"\$(printf '%s' '$JOIN_WORDS' | tr -cs 'A-Za-z' '\\n' | grep -c .)\" -eq 4 ]"
  check "$a approved $label" "[ '$LAST_RC' -eq 0 ]"
  team_join_end "$j"
  check "$j joined" "[ $JOIN_RC -eq 0 ] && pjq -e 'select(.event==\"joined\")' < /tmp/e2e-join-$j.out >/dev/null"
}
# Evidence-free predicate: is member NAME active on peer $1?
is_member() { [ "$(member_role "$1" "$2")" != none ]; }

# A member of the team on peer $1 by NAME (its member id), from `team members --json` (rows of roster::MemberRow, 3.6).
member_id() { tp "$1" team members --json 2>/dev/null | pjq -r --arg n "$2" '[.[] | select(.member_name==$n) | .member][0] // empty'; }
# The (first) device id of member NAME, and the role of member NAME (`team members --json`, 3.14 item 4.1; --all lists cut devices too).
member_dev() { tp "$1" team members --json 2>/dev/null | pjq -r --arg n "$2" '[.[] | select(.member_name==$n) | .device][0] // empty'; }
member_role() { tp "$1" team members --json 2>/dev/null | pjq -r --arg n "$2" '[.[] | select(.member_name==$n) | .role][0] // "none"'; }
member_state_all() { tp "$1" team members --all --json 2>/dev/null | pjq -r --arg n "$2" '[.[] | select(.member_name==$n) | .state][0] // "none"'; }

# One sync of the team on peer $1 (`sync-now --team`, 3.12); the exit status is not an error here.
tsync() { tp "$1" sync-now --team "$TEAM_ID" --format json >/dev/null 2>&1 || true; }
# Every listed peer once, in order, twice (a join and its admin need both directions).
tspread() { for _ in 1 2; do for p in "$@"; do tsync "$p"; done; done; }

# The number of hosts peer $1 sees in the space named $2 (`team status --json`, 3.12).
space_hosts() { tp "$1" team status --json 2>/dev/null | pjq -r --arg s "$2" '[.team.spaces[] | select(.name==$s) | .hosts][0] // 0'; }

# A host that peer $1 CREATES in the space $3 (default main) under the name $2: prints its uid. A forged upsert is void unless its uid derives from
# the signer's device and seq or the signer created it (authority eval content rule), so forged writes reuse a uid the signer really created.
seed_uid() { p=$1; n=$2; sp=${3:-main}; tp "$p" host add --name "$n" --address "$n.internal" >/dev/null 2>&1; tp "$p" team publish "$n" --space "$sp" --json 2>/dev/null | pjq -r '.published[0].uid // empty'; }

# A personal host on peer $1 (to publish afterwards). A throwaway address: nothing connects to it.
add_host() { check "$1 has the host $2" "tp $1 host add --name $2 --address $2.internal"; }

# Snapshot and restore of the Hub's whole profile root (the restore door scenarios 107/108 and the "older backup" of B15).
hub_snapshot() { hubsh "tar -C \"\$HOME/.local/share\" -cf /tmp/hub-$1.tar sshub"; }
hub_rollback() { hubsh "cd \"\$HOME/.local/share/sshub\" && rm -rf teams team-hub/device.key team-hub/claim.hash team-hub/authorized_keys.rendered team-hub/authorized_keys.rendered.gen team-hub/goodbye team-hub/relay && tar -C \"\$HOME/.local/share\" -xf /tmp/hub-$1.tar --exclude=sshub/team-hub/ssh-host-keys"; }


# Evidence for the log (never asserted): the roster and the share databases of every team peer and the Hub, ops by author and state.
team_view() {
  for p in $TEAMPEERS; do
    echo "$p teams: $(tp "$p" team list --json 2>&1 | tr '\n' ' ' | cut -c1-300)"
  done
  for db in roster; do
    echo "hub $db ops (author|seq|kind|state|reason): $(hsq $db "SELECT substr(device_id,1,6)||'|'||seq||'|'||kind||'|'||state||'|'||coalesce(reason,'') FROM sync_ops ORDER BY lamport" | tr '\n' ';')"
  done
}

# Evidence for the log (never asserted): the roster and the share databases of every team peer and the Hub, ops by author and state.
team_view() {
  for p in $TEAMPEERS; do
    echo "$p teams: $(tp "$p" team list --json 2>&1 | tr '\n' ' ' | cut -c1-300)"
  done
  for db in roster; do
    echo "hub $db ops (author|seq|kind|state|reason): $(hsq $db "SELECT substr(device_id,1,6)||'|'||seq||'|'||kind||'|'||state||'|'||coalesce(reason,'') FROM sync_ops ORDER BY lamport" | tr '\n' ';')"
  done
}


# ---- the forger (feature team-test-forger, 3.14 item 6.1): `sshub team-forge key|sign|ingest-op`. All of it needs the e2e peer image.

# peer $1 writes its team device key to /tmp/e2e-key.json (0600) and prints the path.
forge_key() { tp "$1" team-forge key --team "$TEAM_ID" --out /tmp/e2e-key.json >/dev/null && echo /tmp/e2e-key.json; }
# sign SPEC (JSON text) on peer $1 and write the signed op to FILE ($3, default /tmp/e2e-op.json on that peer); the object is printed.
# Add the 4th word `ingest` to also ingest it into the signer's own database (`sign --ingest`, needs spec.db).
forge_sign() {
  p=$1; spec=$2; out=${3:-/tmp/e2e-op.json}; extra=${4:-}
  printf '%s' "$spec" | $C exec -T "$p" sh -c "cat > /tmp/e2e-spec.json && $SSHUB team-forge sign /tmp/e2e-spec.json --out $out ${extra:+--ingest}"
}
# copy a file between two team peers (the runner is the courier, as for the phone texts)
forge_ship() {
  u=""; { [ "$3" = team-hub ] || [ "$3" = team-hub2 ]; } && u="-u hub"
  $C exec -T "$1" cat "$2" | $C exec -T $u "$3" sh -c "cat > $4"
}
# ingest the signed op FILE on peer $1 into the domain DOM of the current team; prints {"outcome":..,"state":..,"reason":..}
forge_ingest() { tp "$1" team-forge ingest-op "$2" --team "$TEAM_ID" --domain "$3"; }
# the spec for a host write by the device of KEYFILE (a file from forge_key) in domain DOM: forge_host_spec KEYFILE DOM SEQ LAMPORT TS UID FIELDS_JSON
# null for SEQ/LAMPORT/TS means "tip + 1 / max + 1 / now" taken from the signer's own database of that domain (3.14 6.1); an explicit number is signed as given.
forge_host_spec() {
  printf '{"signer":{"file":"%s"},"domain":"%s","seq":%s,"lamport":%s,"prev":null,"epoch":0,"ts":%s,"tip":null,"db":{"team":"%s","domain":"%s"},"body":{"HostUpsert":{"host_uid":"%s","fields":%s}}}' "$1" "$2" "$3" "$4" "$5" "$TEAM_ID" "$2" "$6" "$7"
}

# ---- terminal-bound flows (the recovery phrase is shown and typed only on a tty, 3.14 item 1, 3.15 items 2a/2b): driven with expect under a pty.
# The screens are those of 3.15 2a: `Recovery phrase (shown once, write it down):`, ONE line of six lowercase words, `Press Enter to continue`, then
# `Type word <n>:` twice. `team recovery use` prompts `Recovery phrase (six words):`. `expect` is in the peer image.
# tty_create PEER NAME: team create on a pty, saving the phrase to /tmp/e2e-phrase.txt of that peer. Sets TEAM_ID, SPACE_ID from the JSON.
tty_create() {
  p=$1; name=$2; preset=${3:-small}
  out=$($C exec -T "$p" expect -c "
    set timeout 90
    spawn $SSHUB team create $name --hub $HUBADDR --claim $CLAIM --preset $preset --json
    expect {
      -re {(\n|^)([a-z]+( [a-z]+){5})\r?\n} { set f [open /tmp/e2e-phrase.txt w]; puts \$f \$expect_out(2,string); close \$f; set words [split \$expect_out(2,string) { }] }
      timeout { puts \"no recovery phrase shown\"; catch {close}; catch wait r; exit 3 }
    }
    send \"\r\"
    while {1} {
      expect {
        -re {[Ww]ord ([0-9])} { send \"[lindex \$words [expr {\$expect_out(1,string) - 1}]]\r\"; exp_continue }
        eof { break }
        timeout { exit 3 }
      }
    }
    catch wait r
    exit [lindex \$r 3]
  " 2>&1); rc=$?
  echo "--- $p team create $name on a pty (exit $rc)"; printf '%s\n' "$out" | sed 's/^/    | /'
  TEAM_ID=$(printf '%s' "$out" | sed -n 's/.*"team": *"\([0-9a-f]*\)".*/\1/p' | sed -n 1p)
  SPACE_ID=$(printf '%s' "$out" | sed -n 's/.*"space": *"\([0-9a-f]*\)".*/\1/p' | sed -n 1p)
  check "$p created $name with a saved recovery phrase" "[ $rc -eq 0 ] && [ -n '$TEAM_ID' ] && printf '%s' '$out' | grep -q '\"recovery\": *\"saved\"'"
  PHRASE_WORDS=$($C exec -T "$p" cat /tmp/e2e-phrase.txt 2>/dev/null | tr -d '\r')
  check "the phrase is six words" "[ \"\$(printf '%s' '$PHRASE_WORDS' | wc -w)\" -eq 6 ]"
}
# tty_run PEER 'argv...' 'line to type once a prompt matching REGEX appears' REGEX: run an sshub verb on a pty and type one answer.
tty_answer() {
  p=$1; cmd=$2; answer=$3; re=$4
  $C exec -T "$p" expect -c "
    set timeout 30
    spawn $SSHUB $cmd
    expect {
      -re {$re} { send \"$answer\r\" }
      timeout { puts \"tty_answer: no prompt matching $re\"; catch {close}; catch wait r; exit 3 }
    }
    expect {
      eof {}
      timeout { puts \"tty_answer: the verb did not end after the answer\"; catch {close} }
    }
    catch wait r
    exit [lindex \$r 3]
  "
}

# tty_phrase PEER 'sshub verb and args': run a verb that SHOWS a recovery phrase on a pty (same expect driver as tty_create) and save the
# phrase to /tmp/e2e-phrase.txt of that peer; prints the verb's output. Sets PHRASE_WORDS.
tty_phrase() {
  p=$1; cmd=$2
  out=$($C exec -T "$p" expect -c "
    set timeout 90
    spawn $SSHUB $cmd
    expect {
      -re {(\n|^)([a-z]+( [a-z]+){5})\r?\n} { set f [open /tmp/e2e-phrase.txt w]; puts \$f \$expect_out(2,string); close \$f; set words [split \$expect_out(2,string) { }] }
      timeout { puts \"no recovery phrase shown\"; catch {close}; catch wait r; exit 3 }
    }
    send \"\r\"
    while {1} {
      expect {
        -re {[Ww]ord ([0-9])} { send \"[lindex \$words [expr {\$expect_out(1,string) - 1}]]\r\"; exp_continue }
        eof { break }
        timeout { exit 3 }
      }
    }
    catch wait r
    exit [lindex \$r 3]
  " 2>&1); rc=$?
  echo "--- $p $cmd on a pty (exit $rc)"; printf '%s\n' "$out" | sed 's/^/    | /'
  LAST_OUT=$out; LAST_RC=$rc
  PHRASE_WORDS=$($C exec -T "$p" cat /tmp/e2e-phrase.txt 2>/dev/null | tr -d '\r')
}
# the recovery phrase typed on a pty at the prompt of `team recovery use` (the phrase is never argv, env or a pipe): tty_use PEER 'verb args' WORDS
tty_use() { tty_answer "$1" "$2" "$3" 'six words'; }

# The genesis hash (hex64) of the current team as peer $1 stores it, and the id arguments of `team recovery use` (3.15 item 2b; a member name is
# not accepted): recovery_args PEER MEMBER_ID prints them. HUB_FP and TEAM_ID come from hub_init and team_create.
genesis_of() { tsq "$1" roster "SELECT lower(hex(op_hash)) FROM sync_ops WHERE kind='TeamCreate'"; }
recovery_args() { echo "--hub $HUBADDR --team $TEAM_ID --member $2 --hub-fp $HUB_FP --genesis $(genesis_of "$1")"; }
# the recovery card (not secret) out of the output of `team recovery new --json`
card_of() { printf '%s' "$1" | grep -o 'sshub-recovery:1:[A-Za-z0-9_-]*' | sed -n 1p; }

# Hub-side e2e hooks (3.15 item 11): the Hub's forced commands read <profile root>/team-hub/e2e-hooks.env (e2e build only). hub_hooks KEY=VALUE...
# writes it (one line per argument) on team-hub; hub_hooks_clear removes it.
hub_hooks() { hubsh "mkdir -p \"\$HOME/.local/share/sshub/team-hub\" && printf '%s\n' $* > \"\$HOME/.local/share/sshub/team-hub/e2e-hooks.env\""; }
hub_hooks_clear() { hubsh 'rm -f "$HOME/.local/share/sshub/team-hub/e2e-hooks.env"'; }

# The heads of every device in peer $1's database DB (stem), as the JSON `heads` list of a forged seen record (3.15 item 12):
# [{"device":hex16,"seq":N,"prefix":hex16}].
heads_json() {
  tsq "$1" "$2" "SELECT device_id||' '||seq||' '||substr(lower(hex(op_hash)),1,16) FROM sync_ops s WHERE seq=(SELECT max(seq) FROM sync_ops WHERE device_id=s.device_id) AND state IN ('applied','approved','void')" \
    | pjq -R -s -c 'split("\n") | map(select(length>0) | split(" ") | {device:.[0], seq:(.[1]|tonumber), prefix:.[2]})'
}

# A forged seen record (3.15 item 12): peer $1 signs it with the key file $2 (from forge_key) for the roster domain, with counter $3,
# timestamp $4 (a number or null = now) and the heads list $5 (heads_json); it is shipped to the Hub and fed to the Hub's `seen::accept`.
# Prints {"outcome":"accepted|rejected","reason":...}.
seen_put() {
  p=$1; key=$2; counter=$3; ts=$4; heads=$5
  spec=$(printf '{"signer":{"file":"%s"},"domain":"%s","counter":%s,"ts":%s,"heads":%s}' "$key" "$TEAM_ID" "$counter" "$ts" "$heads")
  printf '%s' "$spec" | $C exec -T "$p" sh -c "cat > /tmp/e2e-seen-spec.json && $SSHUB team-forge seen /tmp/e2e-seen-spec.json --out /tmp/e2e-seen.json >/dev/null" || return 1
  forge_ship "$p" /tmp/e2e-seen.json team-hub /tmp/e2e-seen.json || return 1
  thub sshub team-forge put-seen /tmp/e2e-seen.json --team "$TEAM_ID" --domain "$TEAM_ID"
}
