#!/usr/bin/env bash
# ZFS tests: the raw pool reader against `find`, and ffind's txg-cursor index, on
# throwaway file-backed pools. Needs root (passwordless sudo) and the zfs tools.
#
#   tests/zfs.sh [workdir]
#
# Covers pool layouts (single, stripe, mirror, raidz1/2/3, degraded raidz, ashift 9/12,
# compression on/off, large dnodes), fat ZAP directories, child datasets, renames,
# moved subtrees, deletes, and rollback detection.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FE="$ROOT/target/release/ffind"
ZS="$ROOT/target/release/zfsscan"
WORK="${1:-$(mktemp -d)}"
mkdir -p "$WORK"
SRC="$WORK/src"
source "$ROOT/tests/lib.sh"
[[ -x "$FE" && -x "$ZS" ]] || (cd "$ROOT" && cargo build --release -q)
sudo -n true 2>/dev/null || { echo "skip: needs passwordless sudo" >&2; exit 0; }
command -v zpool >/dev/null || { echo "skip: zfs tools not installed" >&2; exit 0; }

POOL="fetest$$"
MNT="$WORK/mnt"
CACHE="$WORK/cache"
DEVS=()
pass=0; fail=0
ok()   { echo "ok   $1"; pass=$((pass+1)); }
bad()  { echo "FAIL $1"; fail=$((fail+1)); }
same() { if diff -q "$2" "$3" >/dev/null; then ok "$1 ($(wc -l < "$2") lines)"; else bad "$1"; diff "$2" "$3" | head -6 || true; fi; }
cleanup() { sudo zpool destroy -f "$POOL" 2>/dev/null || true; sudo rm -rf "$CACHE"; rm -f "$WORK"/vdev*.img; }
trap cleanup EXIT

devlist() { local IFS=:; echo "${DEVS[*]}"; }
# Wait for the forced txg commit however long it takes: the tests compare exact states.
ffind() { sudo env FFIND_ZFS_DEVS="$(devlist)" FFIND_CACHE_DIR="$CACHE" "$FE" --sync-wait 30000 "$@"; }
zs() { local a=(); for d in "${DEVS[@]}"; do a+=(--dev "$d"); done; sudo "$ZS" "${a[@]}" "$@"; }
expect() { sudo find "$1" -mindepth 1 -printf '%P\n' | sort; }
listing() { ffind "$1" -r 2>/dev/null | sed "s|^$1/||" | sort; }
mode() { { ffind --stats -c "$MNT" -r zzz_no_such_name 2>&1 >/dev/null || true; } | sed -n 's/^  catch-up [0-9.]* ms: \([^|]*\) |.*/\1/p' | head -1; }

# make_pool <ndisks> <zpool create args...>
make_pool() {
  local n=$1; shift
  cleanup; mkdir -p "$MNT"; DEVS=()
  for i in $(seq 1 "$n"); do truncate -s 2G "$WORK/vdev$i.img"; DEVS+=("$WORK/vdev$i.img"); done
  sudo zpool create -f -m "$MNT" "$@" "$POOL" ${VDEVS:-"${DEVS[@]}"}
  sudo chown "$USER" "$MNT"
}

# The whole cycle on the current pool: oracle, cold build, three rounds of changes.
exercise() {
  local name=$1
  cp -a "$SRC/." "$MNT/"
  sudo zpool sync "$POOL"
  expect "$MNT" > "$WORK/want.txt"
  zs --dump "$POOL" 2>"$WORK/zs.err" | sort > "$WORK/got.txt" || true
  same "$name: zfsscan == find" "$WORK/want.txt" "$WORK/got.txt"
  grep -q "unsupported dirs 0;" "$WORK/zs.err" || { bad "$name: unsupported directories"; tail -3 "$WORK/zs.err"; }

  listing "$MNT" > "$WORK/got.txt"
  same "$name: ffind cold build" "$WORK/want.txt" "$WORK/got.txt"

  # Round 1: creates, a 30k-entry directory (multi-leaf fat ZAP), renames, a moved subtree.
  mkdir -p "$MNT/new/a/b/c"; echo x > "$MNT/new/a/b/c/file"; : > "$MNT/big/added_one"
  mkdir "$MNT/huge"; (cd "$MNT/huge" && seq -f 'entry_number_%06g_with_some_padding' 1 30000 | xargs touch)
  mv "$MNT/small/s7" "$MNT/moved_s7"
  mv "$MNT/deep/d1/d2" "$MNT/small/s9/d2_moved"
  mv "$MNT/names/with space" "$MNT/names/renamed file"
  ln "$MNT/names/hl_a" "$MNT/new/hl_d"; ln -s nowhere "$MNT/new/link"
  expect "$MNT" > "$WORK/want.txt"; listing "$MNT" > "$WORK/got.txt"
  same "$name: after creates, renames and moves" "$WORK/want.txt" "$WORK/got.txt"
  [[ "$(mode)" == "txg cursor"* ]] && ok "$name: used the txg cursor" || bad "$name: mode was '$(mode)'"

  # Round 2: deletes (files, whole trees, most of the huge directory) and reuse of names.
  rm -rf "$MNT/small/s2"* "$MNT/new" "$MNT/real_include"
  (cd "$MNT/huge" && seq -f 'entry_number_%06g_with_some_padding' 1 29000 | xargs rm)
  rm "$MNT"/big/file_with_a_reasonably_long_name_1*.txt
  mkdir "$MNT/new"; : > "$MNT/new/reborn"
  expect "$MNT" > "$WORK/want.txt"; listing "$MNT" > "$WORK/got.txt"
  same "$name: after deletes" "$WORK/want.txt" "$WORK/got.txt"

  # Round 3: nothing changed.
  listing "$MNT" > "$WORK/got.txt"
  same "$name: unchanged rerun" "$WORK/want.txt" "$WORK/got.txt"
  local q; q=$(ffind -c "$MNT" -r -x reborn 2>/dev/null || true)
  [[ "$q" == 1 ]] && ok "$name: exact-name query" || bad "$name: exact-name query gave '$q'"
}

echo "workdir: $WORK"
[[ -d "$SRC" ]] || build_src

make_pool 1 -o ashift=12;                         exercise "single disk"
make_pool 3 -o ashift=9 -O compression=off;       exercise "stripe, ashift 9, no compression"
VDEVS="mirror $WORK/vdev1.img $WORK/vdev2.img" make_pool 2 -o ashift=12; exercise "mirror"
VDEVS="raidz1 $WORK/vdev1.img $WORK/vdev2.img $WORK/vdev3.img" make_pool 3 -o ashift=12; exercise "raidz1"
VDEVS="raidz2 $WORK/vdev1.img $WORK/vdev2.img $WORK/vdev3.img $WORK/vdev4.img $WORK/vdev5.img" make_pool 5 -o ashift=12 -O dnodesize=auto -O xattr=sa
exercise "raidz2, large dnodes"
VDEVS="raidz3 $WORK/vdev1.img $WORK/vdev2.img $WORK/vdev3.img $WORK/vdev4.img $WORK/vdev5.img $WORK/vdev6.img" make_pool 6 -o ashift=9
exercise "raidz3, ashift 9"

# Degraded raidz1: one disk gone, its data rebuilt from parity.
VDEVS="raidz1 $WORK/vdev1.img $WORK/vdev2.img $WORK/vdev3.img $WORK/vdev4.img" make_pool 4 -o ashift=12
cp -a "$SRC/." "$MNT/"; sudo zpool sync "$POOL"
sudo zpool offline "$POOL" "$WORK/vdev2.img"
DEVS=("$WORK/vdev1.img" "$WORK/vdev3.img" "$WORK/vdev4.img")
mkdir "$MNT/while_degraded"; : > "$MNT/while_degraded/f"; sudo zpool sync "$POOL"
expect "$MNT" > "$WORK/want.txt"
zs --dump "$POOL" 2>"$WORK/zs.err" | sort > "$WORK/got.txt" || true
same "degraded raidz1: zfsscan == find" "$WORK/want.txt" "$WORK/got.txt"
grep -q "raidz reconstructions 0;" "$WORK/zs.err" && bad "degraded raidz1: nothing was reconstructed" || ok "degraded raidz1: blocks rebuilt from parity"
listing "$MNT" > "$WORK/got.txt"
same "degraded raidz1: ffind" "$WORK/want.txt" "$WORK/got.txt"

# Child dataset, and rollback.
make_pool 1 -o ashift=12
cp -a "$SRC/small" "$SRC/names" "$MNT/"
sudo zfs create "$POOL/child"; sudo chown "$USER" "$MNT/child"
cp -a "$SRC/deep" "$MNT/child/"
expect "$MNT" > "$WORK/want.txt"; listing "$MNT" > "$WORK/got.txt"
same "child dataset: parent and child" "$WORK/want.txt" "$WORK/got.txt"
expect "$MNT/child" > "$WORK/want.txt"; listing "$MNT/child" > "$WORK/got.txt"
same "child dataset: child alone" "$WORK/want.txt" "$WORK/got.txt"

sudo zfs snapshot "$POOL@before"
mkdir "$MNT/after_snapshot"; : > "$MNT/after_snapshot/f"; rm -rf "$MNT/small/s1"
expect "$MNT" > "$WORK/want.txt"; listing "$MNT" > "$WORK/got.txt"
same "snapshot taken: cursor continues" "$WORK/want.txt" "$WORK/got.txt"
[[ "$(mode)" == "txg cursor"* ]] && ok "snapshot taken: no rebuild" || bad "snapshot taken: mode was '$(mode)'"
sudo zfs rollback "$POOL@before"
: > "$MNT/written_after_rollback"
expect "$MNT" > "$WORK/want.txt"; listing "$MNT" > "$WORK/got.txt"
same "rollback then write: detected and rebuilt" "$WORK/want.txt" "$WORK/got.txt"

echo
echo "passed $pass, failed $fail"
[[ $fail -eq 0 ]]
