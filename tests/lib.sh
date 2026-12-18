# Shared helpers for the test scripts. Expects $SRC to be set.
export PATH="$PATH:/sbin:/usr/sbin"
export LC_ALL=C

build_src() {
  rm -rf "$SRC"; mkdir -p "$SRC"
  cd "$SRC"
  # Big directory: forces multi-block dirs, and htree after e2fsck -D.
  mkdir big
  for i in $(seq 1 6000); do : > "big/file_with_a_reasonably_long_name_$i.txt"; done
  # Deep tree.
  p=deep; for i in $(seq 1 60); do p="$p/d$i"; done; mkdir -p "$p"; echo leaf > "$p/leaf.txt"
  # Many small dirs (inline_data candidates).
  for i in $(seq 1 300); do mkdir -p "small/s$i"; echo "$i" > "small/s$i/f"; done
  mkdir empty_dir
  # Awkward names.
  mkdir names
  : > "names/with space"; : > "names/üñíçødé-日本語-🙂"; : > "names/$(printf 'bad\xffutf8')"
  : > "names/.hidden"; : > "names/$(printf 'x%.0s' $(seq 1 255))"
  # Symlinks: fast (target in inode) and slow (target in a block).
  ln -s short_target names/fastlink
  ln -s "$(printf 'long/%.0s' $(seq 1 40))target" names/slowlink
  # Hardlinks across dirs.
  echo data > names/hl_a; ln names/hl_a big/hl_b; ln names/hl_a deep/hl_c
  # Files with sizes, including a larger one.
  head -c 123457 /dev/urandom > sized_123457
  head -c 5000000 /dev/urandom > sized_5m
  # A realistic tree.
  cp -a /usr/include real_include 2>/dev/null || true
  cd - >/dev/null
}

