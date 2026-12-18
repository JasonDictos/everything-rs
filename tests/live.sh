#!/usr/bin/env bash
# Live stress tests: ffind's index against `find` on real mounted filesystems, under
# seeded random churn. Needs root (passwordless sudo) and the filesystem's tools.
#
#   tests/live.sh <ext4|zfs|btrfs> [workdir]
#
#   LIVE_ROUNDS=8   churn rounds per variant       LIVE_OPS=400   operations per round
#   LIVE_SEED=1     base seed (a failure prints the seed to reproduce it)
#   LIVE_ONLY=name  run only the variants whose name contains this
#   LIVE_REQUIRE=1  fail instead of skipping when the filesystem isn't available (CI)
#
# Every variant goes through: cold build; rounds of random churn (see tests/churn.py),
# each compared exactly with find, NUL-separated so names with newlines count; a
# check that the cursor (not a rebuild) did the work; queries by exact name, glob and
# type; a large burst; remount; a torn change log; forced compaction; churn while
# searches run; and a rebuild.
set -uo pipefail

FS="${1:?usage: tests/live.sh <ext4|zfs|btrfs> [workdir]}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FF="$ROOT/target/release/ffind"
WORK="${2:-$(mktemp -d)}"
mkdir -p "$WORK"
export PATH="$PATH:/sbin:/usr/sbin"
ROUNDS="${LIVE_ROUNDS:-8}"; OPS="${LIVE_OPS:-400}"; SEED="${LIVE_SEED:-1}"

skip() { echo "skip: $1" >&2; [[ -n "${LIVE_REQUIRE:-}" ]] && exit 1; exit 0; }
[[ -x "$FF" ]] || (cd "$ROOT" && cargo build --release -q -p ffind)
sudo -n true 2>/dev/null || skip "needs passwordless sudo"
case "$FS" in
  ext4)  command -v mkfs.ext4 >/dev/null || skip "mkfs.ext4 not installed" ;;
  zfs)   command -v zpool >/dev/null || skip "zfs tools not installed"
         sudo modprobe zfs 2>/dev/null; [[ -e /dev/zfs ]] || skip "kernel has no zfs" ;;
  btrfs) command -v mkfs.btrfs >/dev/null || skip "mkfs.btrfs not installed"
         grep -qw btrfs /proc/filesystems || sudo modprobe btrfs 2>/dev/null || skip "kernel has no btrfs" ;;
  *) echo "unknown filesystem '$FS'" >&2; exit 2 ;;
esac

MNT="$WORK/mnt"; CACHE="$WORK/cache"; POOL="fflive$$"
LOOPS=(); DEVS=(); pass=0; fail=0; V=""
ok()  { pass=$((pass+1)); [[ -n "${LIVE_VERBOSE:-}" ]] && echo "ok   $V: $1"; return 0; }
bad() { echo "FAIL $V: $1"; fail=$((fail+1)); }

devlist() { local IFS=:; echo "${DEVS[*]:-}"; }
# The test filesystems live on loop devices, which ffind only indexes when told to.
export FFIND_INDEX_REMOVABLE=1
ff() { sudo env FFIND_INDEX_REMOVABLE=1 FFIND_ZFS_DEVS="$(devlist)" FFIND_CACHE_DIR="$CACHE" "$FF" --sync-wait 30000 "$@"; }
stats() { { ff --stats -c "$MNT" -r zzz_no_such_name_zzz 2>&1 >/dev/null || true; }; }
mode() { stats | sed -n 's/^  catch-up [0-9.]* ms: \([^|]*\) |.*/\1/p' | head -1; }

teardown() {
  sudo zpool destroy -f "$POOL" 2>/dev/null
  for _ in 1 2 3; do mountpoint -q "$MNT" && sudo umount "$MNT" 2>/dev/null; done
  for l in "${LOOPS[@]:-}"; do [[ -n "$l" ]] && sudo losetup -d "$l" 2>/dev/null; done
  LOOPS=(); DEVS=()
  sudo rm -rf "$CACHE"; rm -f "$WORK"/disk*.img
}
trap teardown EXIT

# setup <ndisks> <mkfs/zpool args...>
setup() {
  local n=$1; shift
  teardown; mkdir -p "$MNT"
  local imgs=()
  for i in $(seq 1 "$n"); do truncate -s 2G "$WORK/disk$i.img"; imgs+=("$WORK/disk$i.img"); done
  case "$FS" in
    ext4)
      mkfs.ext4 -q -F "$@" "${imgs[0]}" >/dev/null 2>&1 || return 1
      sudo mount -o loop "${imgs[0]}" "$MNT" || return 1 ;;
    zfs)
      DEVS=("${imgs[@]}")
      # A layout word (mirror, raidz1, ...) goes between the pool name and its devices.
      local layout=(); [[ "${1:-}" =~ ^(mirror|raidz[123]?)$ ]] && { layout=("$1"); shift; }
      sudo zpool create -f -m "$MNT" "$@" "$POOL" "${layout[@]}" "${imgs[@]}" || return 1 ;;
    btrfs)
      local devs=()
      for i in "${imgs[@]}"; do local l; l=$(sudo losetup --find --show "$i") || return 1; LOOPS+=("$l"); devs+=("$l"); done
      sudo mkfs.btrfs -q -f "$@" "${devs[@]}" || return 1
      sudo btrfs device scan "${devs[@]}" >/dev/null 2>&1
      sudo mount -o commit=300 "${devs[0]}" "$MNT" || return 1 ;;
  esac
  sudo chown "$USER" "$MNT"
}

remount() {
  case "$FS" in
    ext4)  sudo umount "$MNT" && sudo mount -o loop "$WORK/disk1.img" "$MNT" ;;
    zfs)   sudo zpool export "$POOL" && sudo zpool import -d "$WORK" "$POOL" ;;
    btrfs) sudo umount "$MNT" && sudo mount -o commit=300 "${LOOPS[0]}" "$MNT" ;;
  esac
}

# Exact comparison of the whole tree, NUL-separated.
check() {
  sudo find "$MNT" -mindepth 1 -print0 | sort -z > "$WORK/want.bin"
  ff --stats -0 "$MNT" -r 2>"$WORK/ff.stats" | sort -z > "$WORK/got.bin"
  grep -v -E '^\[|^  (nudge|catch-up|search)' "$WORK/ff.stats" > "$WORK/ff.err" || true
  if cmp -s "$WORK/want.bin" "$WORK/got.bin"; then
    ok "$1 ($(tr -cd '\0' < "$WORK/want.bin" | wc -c) entries)"
  else
    bad "$1 [seed $SEED]: find has $(tr -cd '\0' < "$WORK/want.bin" | wc -c), ffind has $(tr -cd '\0' < "$WORK/got.bin" | wc -c)"
    diff <(tr '\n\0' '?\n' < "$WORK/want.bin") <(tr '\n\0' '?\n' < "$WORK/got.bin") | head -6
    head -3 "$WORK/ff.err"
    echo "  catch-up of the failing run: $(sed -n 's/^  catch-up //p' "$WORK/ff.stats" | head -1)"
  fi
}

# count <description> <find args...> -- <ffind args...>
count() {
  local what=$1; shift; local fa=()
  while [[ "$1" != "--" ]]; do fa+=("$1"); shift; done; shift
  local w g
  w=$(sudo find "$MNT" -mindepth 1 "${fa[@]}" -print0 | tr -cd '\0' | wc -c)
  g=$(ff -0 "$MNT" -r "$@" 2>/dev/null | tr -cd '\0' | wc -c)
  [[ "$w" == "$g" ]] && ok "$what ($w)" || bad "$what [seed $SEED]: find $w, ffind $g"
}

churn() { python3 "$ROOT/tests/churn.py" "$MNT" "$1" "$2"; }

# The change feed: `ffind --follow` must report each create, delete and rename, decoded
# from the filesystem's journal.
has() { grep -qxF -- "$1" "$WORK/follow.out"; }
# Waits (up to 20 s) until the feed has printed every given line. A line that never comes
# is reported by the checks at the end.
feed_until() {
  local line end=$((SECONDS + 20))
  for line in "$@"; do until has "$line" || [[ $SECONDS -ge $end ]]; do sleep 0.1; done; done
}
follow_feed() {
  local f="$MNT/fw"
  : > "$WORK/follow.out"; : > "$WORK/follow.err"   # (the last variant's "following" must not count)
  # Commits that are slow to start, as on a busy disk: files created after a poll began
  # are then already part of it.
  sudo env FFIND_TEST_SLOW_COMMIT_MS=300 FFIND_INDEX_REMOVABLE=1 FFIND_ZFS_DEVS="$(devlist)" FFIND_CACHE_DIR="$CACHE" "$FF" --sync-wait 30000 --watch 0.5 --follow "$MNT" > "$WORK/follow.out" 2> "$WORK/follow.err" &
  # It starts by indexing every filesystem on the machine, which takes a while when the
  # caches are cold.
  local feed=$! end=$((SECONDS + 300))
  until grep -q following "$WORK/follow.err" 2>/dev/null; do
    if [[ $SECONDS -ge $end ]] || ! kill -0 $feed 2>/dev/null; then
      bad "change feed never started: $(head -3 "$WORK/follow.err")"
      sudo pkill -f "ffind --sync-wait 30000 --watch 0.5 --follow $MNT" 2>/dev/null; wait 2>/dev/null
      return
    fi
    sleep 0.1
  done
  mkdir "$f"; : > "$f/one"; mkdir "$f/d"; : > "$f/d/inner"
  feed_until "+ $f/" "+ $f/one" "+ $f/d/" "+ $f/d/inner"
  mv "$f/one" "$f/two"; mv "$f/d" "$f/e"
  if [[ -z "${NO_RENAME:-}" ]]; then feed_until "> $f/one -> $f/two" "> $f/d/ -> $f/e/"; else feed_until "+ $f/two" "+ $f/e/"; fi
  # Files created at different moments of the poll cycle and renamed as soon as they show.
  local i split=0
  for i in 1 2 3 4 5 6 7 8; do
    sleep "0.$((i * 11 % 8))"; : > "$f/g$i"; feed_until "+ $f/g$i"; mv "$f/g$i" "$f/h$i"
  done
  if [[ -z "${NO_RENAME:-}" ]]; then
    feed_until "> $f/g8 -> $f/h8"
    for i in 1 2 3 4 5 6 7 8; do has "> $f/g$i -> $f/h$i" || split=$((split+1)); done
    [[ $split -eq 0 ]] && ok "change feed: renames of just-created files (8 of 8)" || bad "change feed: $split of 8 renames of just-created files not recognised"
  else
    feed_until "+ $f/h8"
  fi
  rm "$f/two"; : > "$f/three"
  feed_until "- $f/two" "+ $f/three"
  rm -rf "$f"
  feed_until "- $f/" "- $f/three" "- $f/e/" "- $f/e/inner"
  sudo pkill -f "ffind --sync-wait 30000 --watch 0.5 --follow $MNT" 2>/dev/null; wait 2>/dev/null
  local miss=""
  for line in "+ $f/" "+ $f/one" "+ $f/d/" "+ $f/d/inner" "- $f/two" "+ $f/three" "- $f/" "- $f/three" "- $f/e/" "- $f/e/inner"; do
    has "$line" || miss="$miss [$line]"
  done
  # A rename is one line where the inode's age can be told (it can't on 128-byte ext
  # inodes, which have no creation time); otherwise a delete and a create.
  has "> $f/one -> $f/two" || { has "- $f/one" && has "+ $f/two"; } || miss="$miss [rename one -> two]"
  has "> $f/d/ -> $f/e/" || { has "- $f/d/" && has "+ $f/e/"; } || miss="$miss [rename d/ -> e/]"
  [[ -z "$miss" ]] && ok "change feed: creates, renames, deletes and a removed tree ($(wc -l < "$WORK/follow.out") lines)" || { bad "change feed is missing:$miss"; head -30 "$WORK/follow.out"; head -3 "$WORK/follow.err"; }
  if [[ -z "${NO_RENAME:-}" ]]; then
    has "> $f/one -> $f/two" && has "> $f/d/ -> $f/e/" && ok "change feed: renames reported as renames" || bad "renames were not recognised: $(grep -E 'one|two|/d/|/e/' "$WORK/follow.out" | tr '\n' ' ')"
  fi
  local stray; stray=$(grep -vc -F "$f" "$WORK/follow.out" || true)
  [[ "$stray" == 0 ]] && ok "change feed: nothing else reported" || bad "change feed has $stray unrelated lines: $(grep -v -F "$f" "$WORK/follow.out" | head -3 | tr '\n' ' ')"
}

variant() {
  V="$FS $1"; shift
  [[ -n "${LIVE_ONLY:-}" && "$V" != *"$LIVE_ONLY"* ]] && return 0
  local before=$fail t0=$SECONDS
  if ! setup "$@"; then
    # Old tools may lack a feature: that is not a failure of ours.
    echo "skip $V: could not create it with these options"; return 0
  fi
  churn $((SEED * 1000)) 600
  check "cold build"

  local cursor=0
  for r in $(seq 1 "$ROUNDS"); do
    churn $((SEED * 1000 + r)) "$OPS"
    check "churn round $r"
    [[ "$(mode)" != "full build"* ]] && cursor=$((cursor+1))
  done
  [[ $cursor -ge $((ROUNDS - 1)) ]] && ok "caught up from the cursor, without rebuilding" || bad "rebuilt in $((ROUNDS - cursor)) of $ROUNDS rounds (mode now: $(mode))"

  mkdir -p "$MNT/q/README.d"; : > "$MNT/q/README"; : > "$MNT/q/readme"; : > "$MNT/q/README.md"; : > "$MNT/q/Makefile"; : > "$MNT/q/x.PDF"
  count "exact name"          -name 'README'      -- README
  count "exact name, any case" -iname 'makefile'  -- -a makefile
  count "glob"                -name '*.rs'        -- '*.rs'
  count "glob, any case"      -iname '*.pdf'      -- -a '*.PDF'
  count "contains"            -name '*report*'    -- '*report*'
  count "directories only"    -type d             -- -t dir '*'
  count "files only"          -type f             -- -t file '*'
  count "symlinks only"       -type l             -- -t link '*'
  count "name with a space"   -name 'with space*' -- 'with space*'
  count "unicode name"        -name '日本語*'       -- '日本語*'

  follow_feed

  mkdir -p "$MNT/burst_dir"; (cd "$MNT/burst_dir" && seq -f 'burst_entry_%06g' 1 20000 | xargs touch)
  check "20,000 files created in one directory"
  (cd "$MNT/burst_dir" && seq -f 'burst_entry_%06g' 1 2 20000 | xargs rm); : > "$MNT/burst_dir/one_more"
  check "half of them deleted"
  # One file added to a 10,000-entry directory must not mean reading all of it again.
  : > "$MNT/burst_dir/just_one_more"; rm "$MNT/burst_dir/burst_entry_000002"
  check "one entry added and one removed in the big directory"
  if [[ -z "${NO_PATCH:-}" ]]; then
    grep -q -E ' [1-9][0-9]* patched from [1-9]' "$WORK/ff.stats" && ok "that was applied entry by entry" || bad "the big directory was re-read whole: $(sed -n 's/^  catch-up //p' "$WORK/ff.stats" | head -1)"
  fi

  if remount; then
    sudo chown "$USER" "$MNT" 2>/dev/null
    check "after a remount, nothing changed"
    churn $((SEED * 1000 + 100)) "$OPS"
    check "after a remount, then churn"
  else
    bad "could not remount"
  fi

  # A crash mid-append leaves a torn record at the end of the log: it must be ignored.
  local log; log=$(sudo sh -c "ls -S '$CACHE'/*.log 2>/dev/null | head -1")
  if [[ -n "$log" ]] && [[ $(sudo stat -c %s "$log") -gt 64 ]]; then
    sudo truncate -s -7 "$log"
    churn $((SEED * 1000 + 101)) 100
    check "after a torn change log"
  fi
  sudo env FFIND_INDEX_REMOVABLE=1 FFIND_TEST_COMPACT=1 FFIND_ZFS_DEVS="$(devlist)" FFIND_CACHE_DIR="$CACHE" "$FF" --sync-wait 30000 -c "$MNT" -r zzz >/dev/null 2>&1
  churn $((SEED * 1000 + 102)) 100
  check "after a forced compaction"

  # Searches while the tree is changing must not fail, and must be exact once it stops.
  churn $((SEED * 1000 + 103)) 1500 & local cp=$!
  local crashed=0
  while kill -0 $cp 2>/dev/null; do
    ff -c "$MNT" -r '*' >/dev/null 2>"$WORK/ff.err"; local rc=$?
    [[ $rc -gt 1 ]] && { crashed=$rc; cat "$WORK/ff.err" | head -3; }
  done
  wait $cp
  [[ $crashed -eq 0 ]] && ok "searches during churn all succeeded" || bad "a search during churn exited with $crashed"
  check "after churn that ran during searches"

  ff --rebuild -c "$MNT" -r zzz >/dev/null 2>&1
  check "after --rebuild"
  echo "$( [[ $fail -eq $before ]] && echo ok || echo FAILED )   $V  ($((SECONDS - t0)) s)"
}

echo "workdir: $WORK   rounds: $ROUNDS x $OPS ops   seed: $SEED"
case "$FS" in
  ext4)
    variant "default"                 1
    variant "1k blocks"               1 -b 1024
    NO_PATCH=1 variant "no journal (sweeps)"     1 -O ^has_journal
    variant "tiny journal (wraps)"    1 -J size=4
    variant "inline data"             1 -O inline_data
    variant "no htree"                1 -O ^dir_index
    variant "no checksums"            1 -O ^metadata_csum
    variant "bigalloc"                1 -O bigalloc -C 16384
    NO_RENAME=1 variant "128-byte inodes"         1 -I 128
    variant "ext3"                    1 -t ext3
    NO_PATCH=1 variant "ext2"                    1 -t ext2
    ;;
  zfs)
    variant "single disk"             1 -o ashift=12
    variant "stripe, ashift 9, uncompressed" 3 -o ashift=9 -O compression=off
    variant "mirror"                  2 mirror -o ashift=12
    variant "raidz1"                  3 raidz1 -o ashift=12
    variant "raidz2, large dnodes"    5 raidz2 -o ashift=12 -O dnodesize=auto -O xattr=sa
    variant "small records"           1 -o ashift=12 -O recordsize=4k
    ;;
  btrfs)
    variant "single device"           1
    variant "raid1, two devices"      2 -d raid1 -m raid1
    variant "4k nodes"                1 -n 4096
    variant "64k nodes"               1 -n 65536
    variant "mixed block groups"      1 --mixed
    ;;
esac

echo
echo "passed $pass, failed $fail"
[[ $fail -eq 0 ]]
