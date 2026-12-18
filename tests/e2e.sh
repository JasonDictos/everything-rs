#!/usr/bin/env bash
# End-to-end tests for ffind against an ext4 image (no root needed).
#
#   tests/e2e.sh [workdir]
#
# Covers: cold build, query semantics vs `find`, sweep resume after offline changes, and
# journal-cursor resume (real jbd2 transactions written with `debugfs jo/jw/jc`).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FE="$ROOT/target/release/ffind"
WORK="${1:-$(mktemp -d)}"
mkdir -p "$WORK"
SRC="$WORK/src"
source "$ROOT/tests/lib.sh"
[[ -x "$FE" ]] || (cd "$ROOT" && cargo build --release -q)

IMG="$WORK/e2e.img"
MP=/mnt/t
ffind() { "$FE" --image "$IMG:$MP" "$@"; }
listing() { ffind "$MP" -r | sed "s|^$MP/||" | grep -v -E '^lost\+found(/|$)' | sort; }
expect() { (cd "$1" && find . -mindepth 1 -printf '%P\n') | sort; }

pass=0; fail=0
ok()   { echo "ok   $1"; pass=$((pass+1)); }
bad()  { echo "FAIL $1"; fail=$((fail+1)); }
same() { # name, then two files
  if diff -q "$2" "$3" >/dev/null; then ok "$1 ($(wc -l < "$2") lines)"; else bad "$1"; diff "$2" "$3" | head -6 || true; fi
}
stats() { { ffind --stats -c zzz_no_such_name 2>&1 >/dev/null || true; }; }
mode() { stats | sed -n 's/^  catch-up [0-9.]* ms: \([^|]*\) |.*/\1/p' | head -1; }
# debugfs edits directory blocks without touching the parent's mtime/ctime, which the
# kernel always updates (POSIX). Emulate the kernel for every directory a script touched.
kernel_touch() { for d in "$@"; do echo "sif $d mtime now"; echo "sif $d ctime now"; done; }
imap_blk() { debugfs -R "imap $1" "$IMG" 2>/dev/null | awk '/located at block/ {gsub(",","",$4); print $4}'; }

echo "workdir: $WORK"
[[ -d "$SRC" ]] || build_src
rm -f "$IMG"; truncate -s 4G "$IMG"
mkfs.ext4 -q -F -d "$SRC" "$IMG" >/dev/null 2>&1
e2fsck -fyD "$IMG" >/dev/null 2>&1 || true
rm -rf "$WORK/.ffind-test-cache"

# 1. Cold build: full listing equals find.
listing > "$WORK/l1"; expect "$SRC" > "$WORK/e1"
same "cold build: full recursive listing" "$WORK/l1" "$WORK/e1"

# 2. Query semantics.
# (A search with no matches exits 1: that is a result here, not a failure.)
q() { { ffind "$@" || true; } | sed "s|^$MP/||" | sort; }
f() { (cd "$SRC" && find . -mindepth 1 "$@" -printf '%P\n') | sort; }
q -x stdio.h > "$WORK/a"; f -name stdio.h > "$WORK/b"; same "exact name (-x stdio.h)" "$WORK/a" "$WORK/b"
q '*.hpp' > "$WORK/a"; f -name '*.hpp' > "$WORK/b"; same "name glob (*.hpp)" "$WORK/a" "$WORK/b"
q -a 'STDIO*' > "$WORK/a"; f -iname 'stdio*' > "$WORK/b"; same "case-insensitive glob (-a STDIO*)" "$WORK/a" "$WORK/b"
q stdio.h > "$WORK/a"; f -name stdio.h > "$WORK/b"; same "plain name is the whole name, like find -name (stdio.h)" "$WORK/a" "$WORK/b"
[[ $(ffind -c stdio || true) -eq $(f -name stdio | wc -l) ]] && ok "plain name does not match substrings (stdio)" || bad "plain name matched substrings"
q '*stdio*' > "$WORK/a"; f -name '*stdio*' > "$WORK/b"; same "contains (*stdio*)" "$WORK/a" "$WORK/b"
q -a 'STDIO.H' > "$WORK/a"; f -iname stdio.h > "$WORK/b"; same "plain name, ignoring case (-a STDIO.H)" "$WORK/a" "$WORK/b"
q -t file '*stdio*' > "$WORK/a"; f -type f -name '*stdio*' > "$WORK/b"; same "type by word (-t file)" "$WORK/a" "$WORK/b"
q -t dir '*c*' > "$WORK/a"; f -type d -name '*c*' > "$WORK/b"; same "type by word (-t dir)" "$WORK/a" "$WORK/b"
q 'c++/*/cstdio' > "$WORK/a"; f -path './*c++/*/cstdio' -not -path './*c++/*/*/cstdio' > "$WORK/b"
same "path glob (c++/*/cstdio)" "$WORK/a" "$WORK/b"
# Headers every system has, so the test doesn't depend on what else is installed.
q 'c++/**/cstdio' > "$WORK/a"; f -path '*c++/*' -name cstdio > "$WORK/b"; same "path glob with ** (c++/**/cstdio)" "$WORK/a" "$WORK/b"
q 'real_include/**/types.h' > "$WORK/a"; f -path './real_include/*' -name types.h > "$WORK/b"; same "path glob with ** from a directory (real_include/**/types.h)" "$WORK/a" "$WORK/b"
ffind "$MP/real_include" | sed "s|^$MP/real_include/||" | sort > "$WORK/a"; (cd "$SRC/real_include" && ls -A) | sort > "$WORK/b"
same "non-recursive path listing" "$WORK/a" "$WORK/b"
q "$MP/deep" -r -t d -x d60 > "$WORK/a"; f -type d -name d60 > "$WORK/b"; same "path + -r + -t d + -x" "$WORK/a" "$WORK/b"
q -t l '*' > "$WORK/a"; f -type l > "$WORK/b"; same "type filter (-t l)" "$WORK/a" "$WORK/b"
[[ $(ffind 'hl_[abc]' | wc -l) -eq 3 ]] && ok "hardlinks listed under every name" || bad "hardlinks"
[[ $(ffind -a 'ÜÑÍÇØDÉ*' | wc -l) -eq 1 ]] && ok "unicode case-insensitive" || bad "unicode case-insensitive"
[[ $(ffind -n 7 '*.h' | wc -l) -eq 7 ]] && ok "--limit" || bad "--limit"
[[ $(ffind -0 '*.h' | tr -cd '\0' | wc -c) -eq $(f -name '*.h' | wc -l) ]] && ok "-0 output" || bad "-0 output"
[[ $(ffind -c '*.h') -eq $(f -name '*.h' | wc -l) ]] && ok "-c count" || bad "-c count"
ffind -s '*.h' > "$WORK/a"; sort "$WORK/a" > "$WORK/b"; same "--sort output is sorted" "$WORK/a" "$WORK/b"

# 3. Sweep resume: offline changes made by debugfs bypass the journal, so the cursor is
#    invalid (superblock written) and the next run must sweep directory inodes.
CSRC="$WORK/src_sweep"; rm -rf "$CSRC"; cp -a "$SRC" "$CSRC"
{
  for i in $(seq 1 3 600); do echo "rm big/file_with_a_reasonably_long_name_$i.txt"; done
  echo "mkdir newdir"; echo "mkdir newdir/inner"; echo "write /etc/hostname newdir/inner/hello.txt"
  echo "rm small/s5/f"; echo "rmdir small/s5"
  echo "ln small/s6/f moved_f"; echo "unlink small/s6/f"
  echo "ln small/s7 moved_s7"; echo "unlink small/s7"          # move a directory
  kernel_touch / big newdir newdir/inner small small/s6 moved_s7
} > "$WORK/sweep.cmds"
debugfs -w -f "$WORK/sweep.cmds" "$IMG" >/dev/null 2>&1
for i in $(seq 1 3 600); do rm "$CSRC/big/file_with_a_reasonably_long_name_$i.txt"; done
mkdir -p "$CSRC/newdir/inner"; : > "$CSRC/newdir/inner/hello.txt"
rm -r "$CSRC/small/s5"; mv "$CSRC/small/s6/f" "$CSRC/moved_f"; mv "$CSRC/small/s7" "$CSRC/moved_s7"
m="$(mode)"; [[ "$m" == *sweep* ]] && ok "offline change detected -> $m" || bad "expected sweep, got: $m"
listing > "$WORK/l3"; expect "$CSRC" > "$WORK/e3"; same "after sweep: listing equals find" "$WORK/l3" "$WORK/e3"
[[ "$(ffind "$MP/moved_s7" -x f)" == "$MP/moved_s7/f" ]] && ok "moved directory resolves at its new path" || bad "moved directory path"
[[ -z "$(ffind "$MP/small" -x s7)" ]] && ok "moved directory gone from its old parent" || bad "moved directory still in old parent"

# 4. Journal cursor: the same kind of changes, but now also logged in a committed jbd2
#    transaction (as the kernel would), on a "live" image. The run must take the journal
#    path, apply exactly that transaction, and end up consistent.
export FFIND_TEST_TRUST_JOURNAL=1
ffind -c x >/dev/null || true   # sync index + cursor
m="$(mode)"; [[ "$m" == *"no new transactions"* ]] && ok "idle run: $m" || bad "expected idle journal, got: $m"
JSRC="$WORK/src_journal"; rm -rf "$JSRC"; cp -a "$CSRC" "$JSRC"
{
  for i in $(seq 2 3 600); do echo "rm big/file_with_a_reasonably_long_name_$i.txt"; done
  echo "mkdir jdir"; echo "write /etc/hostname jdir/from_journal.txt"
  kernel_touch / big jdir
} > "$WORK/j.cmds"
debugfs -w -f "$WORK/j.cmds" "$IMG" >/dev/null 2>&1
for i in $(seq 2 3 600); do rm "$JSRC/big/file_with_a_reasonably_long_name_$i.txt"; done
mkdir "$JSRC/jdir"; : > "$JSRC/jdir/from_journal.txt"
# The kernel journals every metadata block a transaction modifies: the inode-table
# blocks, and the directory blocks themselves. ffind reads only those directory blocks.
dir_blks() { debugfs -R "blocks $1" "$IMG" 2>/dev/null | tr ' ' '\n' | grep -E '^[0-9]+$'; }
blocks=$({ for p in / big jdir jdir/from_journal.txt; do imap_blk "$p"; done; for d in / big jdir; do dir_blks "$d"; done; } | sort -un | paste -sd,)
rm -f "$WORK/jdata"; for b in ${blocks//,/ }; do dd if="$IMG" bs=4096 skip="$b" count=1 status=none >> "$WORK/jdata"; done
printf 'jo\njw -b %s %s\njc\n' "$blocks" "$WORK/jdata" > "$WORK/jw.cmds"
debugfs -w -f "$WORK/jw.cmds" "$IMG" >/dev/null 2>&1
st="$(stats | grep 'catch-up' || true)"
[[ "$st" == *": journal |"* && "$st" == *"1 txns"* ]] && ok "journal transaction applied:${st#*ms:}" || bad "journal path: $st"
[[ "$st" =~ \ [1-9][0-9]*\ patched\ from\ [1-9] ]] && ok "existing directories updated block by block" || bad "expected directories to be patched: $st"
listing > "$WORK/l4"; expect "$JSRC" > "$WORK/e4"; same "after journal catch-up: listing equals find" "$WORK/l4" "$WORK/e4"
m="$(mode)"; [[ "$m" == *"no new transactions"* ]] && ok "cursor advanced past the transaction" || bad "cursor did not advance: $m"

# 5. On-disk database: the change log, torn tails, base generations, compaction.
recs() { stats | sed -n 's/.*log \([0-9]*\) records.*/\1/p' | head -1; }
r="$(recs)"; [[ "$r" -ge 1 ]] && ok "changes live in the append-only log ($r records), base untouched" || bad "expected log records, got '$r'"
LOG="$(ls "$WORK"/.ffind-test-cache/*.log)"
head -c 333 /dev/urandom >> "$LOG"
listing > "$WORK/l5"; same "torn log tail is ignored" "$WORK/l5" "$WORK/e4"
ffind --rebuild -c zzz >/dev/null || true
[[ "$(recs)" == 0 ]] && ok "--rebuild writes a new base and an empty log" || bad "rebuild: log records $(recs)"
listing > "$WORK/l6"; same "after rebuild: listing equals find" "$WORK/l6" "$WORK/e4"
cp "$LOG" "$WORK/old.log"
{ echo "mkdir cdir"; kernel_touch /; } > "$WORK/c.cmds"; debugfs -w -f "$WORK/c.cmds" "$IMG" >/dev/null 2>&1
unset FFIND_TEST_TRUST_JOURNAL   # offline change -> sweep -> one log record
ffind -c zzz >/dev/null || true
FFIND_TEST_COMPACT=1 "$FE" --image "$IMG:$MP" -c zzz >/dev/null 2>&1 || true
[[ "$(recs)" == 0 ]] && ok "compaction folds the log into a new base" || bad "compaction: log records $(recs)"
mkdir -p "$JSRC/cdir"; listing > "$WORK/l7"; expect "$JSRC" > "$WORK/e7"; same "after compaction: listing equals find" "$WORK/l7" "$WORK/e7"
cp "$WORK/old.log" "$LOG"
listing > "$WORK/l8"; same "stale log from an older base is ignored" "$WORK/l8" "$WORK/e7"

echo; echo "passed $pass, failed $fail"
[[ $fail -eq 0 ]]
