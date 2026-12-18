#!/usr/bin/env bash
# Daemon tests: searches from an ordinary user through the root daemon's socket.
# Needs passwordless sudo. Uses its own socket; reads the real indexes (it builds them
# on first use, like any search as root).
#
#   tests/daemon.sh [workdir]
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FF="$ROOT/target/release/ffind"
WORK="${1:-$(mktemp -d)}"
mkdir -p "$WORK"
[[ -x "$FF" ]] || (cd "$ROOT" && cargo build --release -q)
sudo -n true 2>/dev/null || { echo "skip: needs passwordless sudo" >&2; exit 0; }
[[ $(id -u) -ne 0 ]] || { echo "skip: run as an ordinary user" >&2; exit 0; }

# The socket and a copy of the client go where a second user can reach them too.
PUB=$(mktemp -d /var/tmp/ffind_daemon_pub_XXXXXX); chmod 755 "$PUB"; install -m755 "$FF" "$PUB/ffind"
export FFIND_SOCKET="$PUB/ffind-test.sock"
SECRET=/var/tmp/ffind_daemon_test_$$
pass=0; fail=0
ok()  { echo "ok   $1"; pass=$((pass+1)); }
bad() { echo "FAIL $1"; fail=$((fail+1)); }
stop() { sudo pkill -f "ffind --watch 0.5 --quiet" 2>/dev/null; sleep 0.3; }
start() { # group whose members may search
  stop
  (sudo env FFIND_SOCKET="$FFIND_SOCKET" FFIND_GROUP="$1" setsid "$FF" --watch 0.5 --quiet >"$WORK/daemon.log" 2>&1 &)
  for _ in $(seq 600); do sudo env FFIND_SOCKET="$FFIND_SOCKET" "$FF" --status 2>/dev/null | grep -q "^daemon: serving" && return; sleep 0.1; done
  echo "daemon did not start"; cat "$WORK/daemon.log"; exit 1
}
# Another ordinary user, inside or outside the group.
as_nobody() { local gid=$1; shift; sudo setpriv --reuid nobody --regid "$gid" --clear-groups env FFIND_SOCKET="$FFIND_SOCKET" "$PUB/ffind" "$@"; }
trap 'stop; sudo rm -rf "$SECRET"; sudo rm -rf "$PUB"' EXIT
same() { # name, ffind command, find command
  if diff <(eval "$2" 2>/dev/null | sort) <(eval "$3" 2>/dev/null | sort) >/dev/null; then ok "$1"; else bad "$1"; diff <(eval "$2" 2>/dev/null | sort) <(eval "$3" 2>/dev/null | sort) | head -4; fi
}

sudo mkdir -p "$SECRET/hidden/deeper" && sudo touch "$SECRET/hidden/deeper/zz_daemon_secret" && sudo chmod 711 "$SECRET" && sudo chmod 700 "$SECRET/hidden"

# Members of the group search everything, like members of the docker group. The test uses
# our own group in place of "ffind", so no group has to be created.
start "$(id -gn)"
[[ "$(stat -c '%U:%G %a' "$FFIND_SOCKET")" == "root:$(id -gn) 660" ]] && ok "socket belongs to root and the group, mode 660" || bad "socket is $(stat -c '%U:%G %a' "$FFIND_SOCKET")"
{ "$FF" --stats -c zz_none 2>&1 || true; } | grep -q "answered for uid $(id -u)" && ok "a member is answered by the daemon" || bad "not answered by the daemon"
same "/etc recursive == find as root"    "$FF /etc -r '*'"             "sudo find /etc -mindepth 1"
same "/root == find as root"             "$FF /root -r '*'"            "sudo find /root -mindepth 1"
same "home, *.rs == find"                "$FF ~ -r '*.rs'"             "sudo find ~ -name '*.rs'"
same "relative path"                     "cd /usr/share && $FF ./doc -t d '*'" "find /usr/share/doc -mindepth 1 -maxdepth 1 -type d"
[[ "$("$FF" -c zz_daemon_secret)" == 1 ]] && ok "a member sees names in other users' private directories" || bad "a member does not see every name"
[[ "$("$FF" -c -x passwd)" == "$(sudo "$FF" -c -x passwd)" ]] && ok "member == root" || bad "member != root"
"$FF" -l zz_daemon_secret | grep -qE '^. +- +- ' && ok "but not their details: the worker runs as the member" || bad "details leaked: $("$FF" -l zz_daemon_secret)"
[[ "$(as_nobody "$(id -g)" -c zz_daemon_secret)" == 1 ]] && ok "another user in the group: same" || bad "another member is not served"

# Anyone else: refused by the kernel, told why, and served by a walk as themselves.
out=$(as_nobody nogroup --stats -c zz_daemon_secret 2>&1)
[[ "$out" == *"not in the"*"group"* && "$out" != *"answered for uid"* ]] && ok "a non-member is refused and told how to join" || bad "non-member: $(head -3 <<<"$out")"
[[ "$(as_nobody nogroup -q -c zz_daemon_secret 2>/dev/null)" == 0 ]] && ok "a non-member sees only what they can read" || bad "a non-member saw the secret name"

touch ~/zz_daemon_fresh_$$; [[ "$("$FF" -c zz_daemon_fresh_$$)" == 1 ]] && ok "new file found at once" || bad "new file not found"
rm ~/zz_daemon_fresh_$$;    [[ "$("$FF" -c zz_daemon_fresh_$$ 2>/dev/null)" == 0 ]] && ok "deleted file gone at once" || bad "deleted file still listed"

# Freshness must hold while other searches are asking for commits too.
miss=0
(for _ in $(seq 60); do "$FF" -c zz_none >/dev/null 2>&1; done) & bg=$!
for i in $(seq 12); do
  f=~/zz_daemon_busy_$$_$i; touch "$f"
  [[ "$("$FF" --sync-wait 5000 -c "${f##*/}" 2>/dev/null)" == 1 ]] || miss=$((miss+1)); rm -f "$f"
done
kill $bg 2>/dev/null; wait $bg 2>/dev/null
[[ $miss -eq 0 ]] && ok "new files found while others search (12 of 12)" || bad "missed $miss of 12 new files while others search"

# Clients that never read their output hold one user's workers. Another user must still
# be served (root doesn't count: it searches without the daemon).
for _ in $(seq 12); do "$FF" '*' 2>/dev/null | sleep 6 & done; sleep 0.5
t=$(date +%s%N)
out=$(as_nobody "$(id -g)" --stats -c zz_none 2>&1 || true)
el=$(( ($(date +%s%N)-t)/1000000 ))
[[ "$out" == *"answered for uid $(id -u nobody)"* && $el -lt 4000 ]] && ok "one user's stalled clients don't block another user ($el ms)" || bad "second user waited $el ms or wasn't served: $(tail -2 <<<"$out")"
wait

"$FF" '*' 2>/dev/null | head -3 >/dev/null; [[ ${PIPESTATUS[0]} -le 1 ]] && ok "closed pipe ends cleanly" || bad "closed pipe: exit ${PIPESTATUS[0]}"
"$FF" --status | head -2 | grep -q "^daemon: serving" && ok "--status through the daemon" || bad "--status"
# Root-only options run locally as the user (no daemon, no devices): the daemon's
# databases must be untouched.
# (The directory is root-only: the glob has to expand as root.)
dbstate() { sudo sh -c 'stat -c "%n %Y %s" /var/cache/ffind/*.db'; }
before=$(dbstate)
"$FF" --rebuild -c x >/dev/null 2>&1 || true
after=$(dbstate)
if [[ -z "$before" ]]; then bad "no daemon databases to check"
elif [[ "$before" == "$after" ]]; then ok "--rebuild by a user leaves the daemon's databases alone"
else bad "a user's --rebuild rewrote the daemon's databases"; fi

"$FF" -l '*' >/dev/null 2>&1 & p=$!; sleep 0.2; kill -INT $p 2>/dev/null; wait $p 2>/dev/null; sleep 0.6
n=$(pgrep -u "$(id -u)" -f "ffind --watch 0.5 --quiet" | wc -l)
[[ $n -eq 0 ]] && ok "Ctrl-C leaves no worker behind" || bad "Ctrl-C left $n workers"

want=$("$FF" -c -x passwd); for i in $(seq 25); do "$FF" -c -x passwd >"$WORK/par_$i" 2>&1 & done; wait
[[ $(cat "$WORK"/par_* | sort -u) == "$want" ]] && ok "25 clients at once agree ($want)" || bad "concurrent clients disagree: $(cat "$WORK"/par_* | sort | uniq -c | tr '\n' ' ')"

start "no-such-group-$$"
[[ "$(stat -c '%U:%G %a' "$FFIND_SOCKET")" == "root:root 600" ]] && ok "no such group: only root can connect" || bad "no such group: socket is $(stat -c '%U:%G %a' "$FFIND_SOCKET")"

stop
"$FF" -c /etc -x passwd 2>/dev/null | grep -qx 1 && ok "no daemon: falls back to walking" || bad "no daemon: fallback failed"

echo; echo "passed $pass, failed $fail"
[[ $fail -eq 0 ]]
