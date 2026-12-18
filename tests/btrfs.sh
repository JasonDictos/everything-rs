#!/usr/bin/env bash
# btrfs tests: ffind's tree-search index against `find`, on throwaway loop images.
# Needs root (passwordless sudo), mkfs.btrfs and a kernel with btrfs.
#
#   tests/btrfs.sh [workdir]
#
# Covers the cold build, the transaction cursor (creates, a 30k-entry directory, renames,
# moved subtrees, deletes) with a 5-minute commit interval so only the nudge commits,
# nested subvolumes and snapshots, a subvolume mounted on its own, and two-device RAID1.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FF="$ROOT/target/release/ffind"
WORK="${1:-$(mktemp -d)}"
mkdir -p "$WORK"
SRC="$WORK/src"
source "$ROOT/tests/lib.sh"
[[ -x "$FF" ]] || (cd "$ROOT" && cargo build --release -q -p ffind)
sudo -n true 2>/dev/null || { echo "skip: needs passwordless sudo" >&2; exit 0; }
command -v mkfs.btrfs >/dev/null || { echo "skip: mkfs.btrfs not installed" >&2; exit 0; }
grep -qw btrfs /proc/filesystems || sudo modprobe btrfs 2>/dev/null || { echo "skip: kernel has no btrfs" >&2; exit 0; }

MNT="$WORK/mnt"
MNT2="$WORK/mnt2"
CACHE="$WORK/cache"
LOOPS=()
pass=0; fail=0
ok()   { echo "ok   $1"; pass=$((pass+1)); }
bad()  { echo "FAIL $1"; fail=$((fail+1)); }
same() { if diff -q "$2" "$3" >/dev/null; then ok "$1 ($(wc -l < "$2") lines)"; else bad "$1"; diff "$2" "$3" | head -6 || true; fi; }
cleanup() {
  sudo umount "$MNT2" 2>/dev/null || true
  sudo umount "$MNT" 2>/dev/null || true
  for l in "${LOOPS[@]:-}"; do [[ -n "$l" ]] && sudo losetup -d "$l" 2>/dev/null || true; done
  LOOPS=()
  sudo rm -rf "$CACHE"; rm -f "$WORK"/disk*.img
}
trap cleanup EXIT

# Wait for the commit nudge however long it takes: the tests compare exact states.
# The test filesystems live on loop devices, which ffind only indexes when told to.
ff() { sudo env FFIND_INDEX_REMOVABLE=1 FFIND_CACHE_DIR="$CACHE" "$FF" --sync-wait 30000 "$@"; }
expect() { sudo find "$1" -mindepth 1 -printf '%P\n' | sort; }
listing() { ff "$1" -r 2>/dev/null | sed "s|^$1/||" | sort; }
mode() { { ff --stats -c "$MNT" -r zzz_no_such_name 2>&1 >/dev/null || true; } | sed -n 's/^  catch-up [0-9.]* ms: \([^|]*\) |.*/\1/p' | head -1; }
reread() { { ff --stats -c "$MNT" -r zzz_no_such_name 2>&1 >/dev/null || true; } | sed -n 's/.* \([0-9]*\) dirs re-read.*/\1/p' | head -1; }

# make_fs <ndisks> <mkfs args...>   (mounted with a 5-minute commit interval)
make_fs() {
  local n=$1; shift
  cleanup; mkdir -p "$MNT" "$MNT2"
  local devs=()
  for i in $(seq 1 "$n"); do
    truncate -s 3G "$WORK/disk$i.img"
    local l; l=$(sudo losetup --find --show "$WORK/disk$i.img"); LOOPS+=("$l"); devs+=("$l")
  done
  sudo mkfs.btrfs -q -f "$@" "${devs[@]}"
  sudo btrfs device scan "${devs[@]}" >/dev/null 2>&1 || true
  sudo mount -o commit=300 "${devs[0]}" "$MNT"
  sudo chown "$USER" "$MNT"
}

exercise() {
  local name=$1
  cp -a "$SRC/." "$MNT/"
  expect "$MNT" > "$WORK/want.txt"; listing "$MNT" > "$WORK/got.txt"
  same "$name: cold build == find" "$WORK/want.txt" "$WORK/got.txt"

  mkdir -p "$MNT/new/a/b/c"; echo x > "$MNT/new/a/b/c/file"; : > "$MNT/big/added_one"
  mkdir "$MNT/huge"; (cd "$MNT/huge" && seq -f 'entry_number_%06g_with_some_padding' 1 30000 | xargs touch)
  mv "$MNT/small/s7" "$MNT/moved_s7"
  mv "$MNT/deep/d1/d2" "$MNT/small/s9/d2_moved"
  mv "$MNT/names/with space" "$MNT/names/renamed file"
  ln "$MNT/names/hl_a" "$MNT/new/hl_d"; ln -s nowhere "$MNT/new/link"
  expect "$MNT" > "$WORK/want.txt"; listing "$MNT" > "$WORK/got.txt"
  same "$name: after creates, renames and moves" "$WORK/want.txt" "$WORK/got.txt"
  [[ "$(mode)" == "transaction cursor"* ]] && ok "$name: used the transaction cursor" || bad "$name: mode was '$(mode)'"

  : > "$MNT/huge/one_more_entry"; rm "$MNT/huge/entry_number_000017_with_some_padding"
  expect "$MNT" > "$WORK/want.txt"; listing "$MNT" > "$WORK/got.txt"
  same "$name: small change to a 30k-entry directory" "$WORK/want.txt" "$WORK/got.txt"
  local logsz; logsz=$(sudo sh -c "cat '$CACHE'/*.log | wc -c")
  : > "$MNT/huge/and_another"; listing "$MNT" > /dev/null
  local grew=$(( $(sudo sh -c "cat '$CACHE'/*.log | wc -c") - logsz ))
  [[ $grew -lt 4096 ]] && ok "$name: that change is logged as a difference ($grew bytes)" || bad "$name: log grew by $grew bytes for one new entry"

  rm -rf "$MNT/small/s2"* "$MNT/new" "$MNT/real_include"
  (cd "$MNT/huge" && seq -f 'entry_number_%06g_with_some_padding' 100 29000 | xargs rm)
  rm "$MNT"/big/file_with_a_reasonably_long_name_1*.txt
  mkdir "$MNT/new"; : > "$MNT/new/reborn"
  expect "$MNT" > "$WORK/want.txt"; listing "$MNT" > "$WORK/got.txt"
  same "$name: after deletes" "$WORK/want.txt" "$WORK/got.txt"

  listing "$MNT" > "$WORK/got.txt"
  same "$name: unchanged rerun" "$WORK/want.txt" "$WORK/got.txt"
  [[ "$(reread)" == 0 ]] && ok "$name: an unchanged rerun re-reads nothing" || bad "$name: unchanged rerun re-read $(reread) dirs"

  sudo btrfs filesystem sync "$MNT"; : > "$MNT/after_commit"
  expect "$MNT" > "$WORK/want.txt"; listing "$MNT" > "$WORK/got.txt"
  same "$name: across a commit" "$WORK/want.txt" "$WORK/got.txt"
}

echo "workdir: $WORK"
[[ -d "$SRC" ]] || build_src

make_fs 1;                         exercise "single device"
make_fs 2 -d raid1 -m raid1;       exercise "raid1, two devices"

# Nested subvolumes and snapshots: listed in the parent's index, contents walked.
make_fs 1
cp -a "$SRC/small" "$SRC/names" "$MNT/"
listing "$MNT" > /dev/null
sudo btrfs subvolume create "$MNT/sub" >/dev/null; sudo chown "$USER" "$MNT/sub"
cp -a "$SRC/deep" "$MNT/sub/"; mkdir "$MNT/sub/inner"; : > "$MNT/sub/inner/zz_in_subvolume"
sudo btrfs subvolume snapshot "$MNT" "$MNT/snap_of_root" >/dev/null
expect "$MNT" > "$WORK/want.txt"; listing "$MNT" > "$WORK/got.txt"
same "nested subvolume and snapshot: everything listed" "$WORK/want.txt" "$WORK/got.txt"
[[ "$(ff -c "$MNT" -r -x zz_in_subvolume)" == 1 ]] && ok "name inside a nested subvolume found" || bad "name inside a nested subvolume missing"
expect "$MNT/sub/deep" > "$WORK/want.txt"; listing "$MNT/sub/deep" > "$WORK/got.txt"
same "path inside a nested subvolume" "$WORK/want.txt" "$WORK/got.txt"
expect "$MNT/small" > "$WORK/want.txt"; listing "$MNT/small" > "$WORK/got.txt"
same "subtree of the indexed subvolume" "$WORK/want.txt" "$WORK/got.txt"
ff "$MNT" | sort > "$WORK/got.txt"; sudo find "$MNT" -mindepth 1 -maxdepth 1 | sort > "$WORK/want.txt"
same "non-recursive listing shows subvolumes as entries" "$WORK/want.txt" "$WORK/got.txt"

# The same subvolume mounted on its own somewhere else: its own index.
sudo mount -o subvol=sub "${LOOPS[0]}" "$MNT2"
: > "$MNT2/inner/zz_via_second_mount"
expect "$MNT2" > "$WORK/want.txt"; listing "$MNT2" > "$WORK/got.txt"
same "subvolume mounted on its own" "$WORK/want.txt" "$WORK/got.txt"
expect "$MNT" > "$WORK/want.txt"; listing "$MNT" > "$WORK/got.txt"
same "parent mount still complete" "$WORK/want.txt" "$WORK/got.txt"
sudo btrfs subvolume delete "$MNT/snap_of_root" >/dev/null
expect "$MNT" > "$WORK/want.txt"; listing "$MNT" > "$WORK/got.txt"
same "after deleting the snapshot" "$WORK/want.txt" "$WORK/got.txt"

# A running daemon must not keep a btrfs filesystem from being unmounted.
SOCK="$WORK/btrfs-test.sock"
(sudo env FFIND_INDEX_REMOVABLE=1 FFIND_SOCKET="$SOCK" FFIND_CACHE_DIR="$CACHE" setsid "$FF" --watch 0.3 --quiet >"$WORK/daemon.log" 2>&1 &)
for _ in $(seq 50); do [[ -S "$SOCK" ]] && break; sleep 0.1; done
sleep 1.5
[[ "$(FFIND_SOCKET="$SOCK" "$FF" --sync-wait 30000 -c "$MNT" -r -x zz_in_subvolume 2>/dev/null)" == 1 ]] && ok "daemon serves the btrfs index" || bad "daemon does not serve the btrfs index"
sudo umount "$MNT2" && sudo umount "$MNT" && ok "unmount works while the daemon runs" || bad "the daemon keeps the filesystem busy"
sudo pkill -f "ffind --watch 0.3 --quiet" || true
sudo rm -f "$SOCK" "$SOCK.nudge"

echo
echo "passed $pass, failed $fail"
[[ $fail -eq 0 ]]
