#!/usr/bin/env bash
# Reproducible search benchmark: ffind against find, fd and plocate, with hyperfine.
#
#   tests/bench.sh [--cold] [NAME]        (NAME: an exact file name, default passwd)
#
# Every tool searches the same mounted filesystems for the same exact name, as root so
# that all of them see every file. Match counts are printed first: timings only compare
# if the counts agree (plocate's are as of its last updatedb, which is run and timed
# here). Tools that aren't installed are left out and named.
#
#   --cold   also measure with empty caches. This drops the whole machine's page cache
#            before every run (/proc/sys/vm/drop_caches), which slows everything else
#            down for a while. ZFS keeps its own cache (the ARC), which this doesn't
#            fully empty.
set -euo pipefail

cold=0; name=passwd
for a in "$@"; do case "$a" in --cold) cold=1 ;; -*) sed -n '2,17p' "$0"; exit 2 ;; *) name=$a ;; esac; done
command -v hyperfine >/dev/null || { echo "needs hyperfine" >&2; exit 1; }
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FF="$ROOT/target/release/ffind"
[[ -x "$FF" ]] || (cd "$ROOT" && cargo build --release -q -p ffind)

mapfile -t mnts < <(findmnt -rn -o TARGET,FSTYPE | awk '$2 ~ /^(ext[234]|zfs|btrfs|xfs)$/ {print $1}')
fd=$(command -v fd || command -v fdfind || true)
echo "machine: $(uname -r), $(nproc) CPUs, $(free -g | awk '/Mem:/ {print $2}') GiB RAM"
findmnt -rn -o TARGET,FSTYPE,SIZE -t ext4,zfs,btrfs,xfs | sed 's/^/  /'

declare -A cmd
cmd[ffind]="$FF -I --no-sync $name"
cmd[ffind+commit]="$FF -I $name"
cmd[ffind-walk]="$FF --no-index $name"
cmd[find]="find ${mnts[*]} -xdev -name $name"
[[ -n "$fd" ]] && cmd[fd]="$fd -uu --one-file-system --glob $name ${mnts[*]}" || echo "fd: not installed"
if command -v plocate >/dev/null; then
  echo "updatedb: $( { /usr/bin/time -f '%e s' sudo updatedb; } 2>&1 | tail -1)"
  cmd[plocate]="plocate -b '\\$name'"
else
  echo "plocate: not installed"
fi

order=(ffind ffind+commit ffind-walk find fd plocate)
sudo "$FF" -c "$name" >/dev/null 2>&1 || true   # build the indexes
echo; echo "matches for '$name':"
for t in "${order[@]}"; do [[ -n "${cmd[$t]:-}" ]] && printf '  %-13s %s\n' "$t" "$(sudo sh -c "${cmd[$t]}" 2>/dev/null | wc -l)"; done

args=(); for t in "${order[@]}"; do [[ -n "${cmd[$t]:-}" ]] && args+=(-n "$t" "sudo ${cmd[$t]}"); done
echo; echo "== warm cache"
hyperfine -i --warmup 3 --export-markdown "$ROOT/target/bench-warm.md" "${args[@]}"
if [[ $cold -eq 1 ]]; then
  echo; echo "== cold cache"
  hyperfine -i --runs 5 --prepare 'sync; echo 3 | sudo tee /proc/sys/vm/drop_caches' --export-markdown "$ROOT/target/bench-cold.md" "${args[@]}"
fi
