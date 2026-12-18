#!/usr/bin/env bash
# Oracle test for the ext4 raw parser. Needs no root: images are built with
# `mkfs.ext4 -d` (populate from a directory) and changed with `debugfs -w`.
#
#   tests/oracle.sh [workdir]
#
# For each feature set: build image -> ext4scan --dump -> diff against `find` on the source.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCAN="$ROOT/target/release/ext4scan"
WORK="${1:-$(mktemp -d)}"
export PATH="$PATH:/sbin:/usr/sbin"
export LC_ALL=C
mkdir -p "$WORK"
SRC="$WORK/src"

[[ -x "$SCAN" ]] || (cd "$ROOT" && cargo build --release -q)

# Normalise: dirs get size 0 and mtime 0 (dir sizes and mtimes differ between filesystems).
norm() { awk -F'\t' 'BEGIN{OFS="\t"} $1=="d"{$2=0;$3=0} {print}' | grep -v -P '^d\t0\t0\tlost\+found$|\tlost\+found/' | sort; }
oracle() { (cd "$1" && find . -mindepth 1 -printf '%y\t%s\t%T@\t%P\n') | awk -F'\t' 'BEGIN{OFS="\t"} {split($3,a,"."); $3=a[1]; print}' | norm; }

source "$ROOT/tests/lib.sh"

pass=0; fail=0
check() { # name image src
  local name="$1" img="$2" src="$3"
  local got="$WORK/$name.got" exp="$WORK/$name.exp"
  if ! "$SCAN" "$img" --dump | norm > "$got"; then echo "FAIL $name (scan error)"; fail=$((fail+1)); return; fi
  oracle "$src" > "$exp"
  local summary; summary="$("$SCAN" "$img" | grep -E '^(pass|total|dir kinds|checksums|errors)' | tr -s ' ' | paste -sd'|' -)"
  if diff -q "$exp" "$got" >/dev/null; then
    echo "ok   $name  ($(wc -l < "$exp") names)"
    pass=$((pass+1))
  else
    echo "FAIL $name  $(diff "$exp" "$got" | grep -c '^[<>]') differing lines; see $WORK/$name.{exp,got}"
    diff "$exp" "$got" | head -5
    fail=$((fail+1))
  fi
  echo "     $summary" | sed 's/|/\n     /g' | grep -E 'kinds|checksums|errors'
}

mk() { # name mkfs-args...
  local name="$1"; shift
  local img="$WORK/$name.img"
  rm -f "$img"; truncate -s 4G "$img"
  mkfs.ext4 -q -F -d "$SRC" "$@" "$img" >/dev/null 2>&1 || { echo "skip $name (mkfs failed: $*)" >&2; return 1; }
  echo "$img"
}

echo "workdir: $WORK"
build_src
echo "source: $(find "$SRC" | wc -l) paths"

declare -A CASES=(
  [default]=""
  [inline_data]="-O inline_data"
  [no_csum]="-O ^metadata_csum"
  [ext3_blockmap]="-t ext3"
  [blk1k]="-b 1024"
  [meta_bg]="-O meta_bg,^resize_inode"
  [inode128]="-I 128"
  [bigalloc]="-O bigalloc -C 16384"
  [csum_seed]="-O metadata_csum_seed"
  [large_dir]="-O large_dir"
)
for name in $(printf '%s\n' "${!CASES[@]}" | sort); do
  # shellcheck disable=SC2086
  img="$(mk "$name" ${CASES[$name]})" || continue
  check "$name" "$img" "$SRC"
done

# htree: e2fsck -D rebuilds and indexes directories.
img="$(mk htree)"; e2fsck -fyD "$img" >/dev/null 2>&1 || true
check htree "$img" "$SRC"

# Churn: delete entries in the middle of dir blocks, add a dir; mirror it on a copy of the source.
img="$(mk churn)"; e2fsck -fyD "$img" >/dev/null 2>&1 || true
CSRC="$WORK/src_churn"; rm -rf "$CSRC"; cp -a "$SRC" "$CSRC"
{
  for i in $(seq 100 7 3000); do echo "rm big/file_with_a_reasonably_long_name_$i.txt"; done
  echo "mkdir newdir"; echo "rm \"names/with space\""
} > "$WORK/churn.cmds"
debugfs -w -f "$WORK/churn.cmds" "$img" >/dev/null 2>&1
for i in $(seq 100 7 3000); do rm "$CSRC/big/file_with_a_reasonably_long_name_$i.txt"; done
mkdir "$CSRC/newdir"; rm "$CSRC/names/with space"
check churn "$img" "$CSRC"

echo
echo "passed $pass, failed $fail"
[[ $fail -eq 0 ]]
