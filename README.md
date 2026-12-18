# ffind: fast find for Linux (ext4, ZFS and btrfs)

**`ffind` is a blazing-fast file search CLI for Linux, written in Rust.** It's a `find`, `locate`,
`mlocate` and `plocate` alternative that works like [voidtools Everything](https://www.voidtools.com/)
on Windows. Instead of the NTFS MFT and USN journal, it reads **ext4, ZFS and btrfs metadata
directly** and keeps an on-disk index current by following each filesystem's own change
record: the **ext4 (jbd2) journal**, **ZFS transaction groups** and **btrfs transaction ids**.
You need no `updatedb` cron job and no inotify watches, and results are never stale.

```sh
ffind nginx.conf                 # where is it, on any disk
ffind -a '*.pdf' -n 20           # first 20 PDFs, case-insensitive
ffind ~/src '*.rs' -r -c         # count Rust files under ~/src
ffind 'include/**/ssl.h'         # path globs with **
ffind --size +1G -l -s '*'       # every file over 1 GiB
ffind --mtime -15m -t f '*'      # files changed in the last 15 minutes
```

## Why

| | `ffind` | `find` | `locate` / `plocate` | `fd` |
|---|---|---|---|---|
| Name search over 7M files on 5 filesystems | **0.06 s** | several seconds | fast | walks the tree |
| Sees files created a moment ago | **yes** (journal cursor + commit nudge) | yes | no (until `updatedb`) | yes |
| Background service | optional root daemon with a socket, so users search without sudo | none | `updatedb` cron | none |
| Works on any filesystem | yes (parallel walk fallback) | yes | yes | yes |

Measured on a desktop with two NVMe ext4 filesystems (4.8M files), an 8-SSD ZFS stripe
(1.4M files) and a degraded RAID-Z2 pool of hard drives (0.8M files). First index builds
took 6.5 s (ext4), 2 s (SSD pool) and 47 s (HDD pool). After that a catch-up takes
milliseconds. On a second machine, a btrfs `/home` with 4.4M files indexed in 0.8 s. See [USAGE.md](USAGE.md#how-it-works).

## Features

- **Raw ext4 indexing**: parallel, bitmap-guided reads of inode tables and directory
  blocks (extents, htree, inline data, `metadata_csum` verified). ext2 and ext3 work too.
- **ext4 journal cursor**: each run resumes from the last jbd2 transaction it saw and
  re-reads only the directories that changed.
- **Raw ZFS indexing**: reads the pool's devices directly: labels, uberblocks, block
  pointers, dnodes and ZAP directories, with fletcher4/SHA-256 verification and LZ4
  decompression. Stripes, mirrors and RAID-Z1/2/3 work, including degraded RAID-Z
  (missing data is rebuilt from parity).
- **ZFS transaction-group cursor**: every ZFS block pointer records the txg it was born
  in. A catch-up walks the dataset's object table and skips everything not newer than
  the saved txg, the way `zfs send -i` finds changes, so it reads only what changed.
- **btrfs indexing with a transaction cursor**: reads each mounted subvolume through
  the kernel's tree-search ioctl (the mechanism behind `btrfs subvolume find-new`), so
  every RAID profile works. A search with a minimum transaction id skips all older tree
  nodes. Nested subvolumes and snapshots are walked.
- **On-disk database**: an mmap'd base index plus an append-only, CRC-checked change log,
  compacted automatically.
- **Optional daemon** (`ffind --watch`, or `./install.sh --service`): keeps the indexes
  loaded in memory and current, and answers searches from any user over a Unix socket,
  with every name visible, like Everything's service on Windows. It can be limited to
  one group.
- **Tray app** (`ffind-tray`, Qt 6/QML via cxx-qt): a search-as-you-type box in the
  system tray, with open, show-in-folder and copy-path actions.
- **Globs and path globs**: `*.rs`, `IMG_????.jpg`, `src/**/*.h`, `/home/*/.ssh/id_*`, plus
  `-a` for case-insensitive and Unicode-aware matching.
- **find-style filters**: type (`-t f d l`), size, mtime, exact name, limit, sort,
  NUL-separated output for `xargs -0`.
- **Streaming, parallel output** from every filesystem at once.
- **Everything else is still searched** (XFS, FAT, /tmp): a work-stealing
  parallel `getdents` walker, typically 5-15x faster than `find`.
- **An admin tool**: it indexes the whole system. The database is root-only (mode 0600).
  Without the daemon, non-root users only get what they can walk themselves. With it,
  set `FFIND_GROUP` to filter results for users outside a group.
- **Small**: pure Rust with 3 dependencies (`libc`, `memchr`, `memmap2`). The `ext4` and
  `zfs` parser crates have none beyond `libc`.

## Install

```sh
git clone https://github.com/JasonDictos/ffind-rs && cd ffind-rs
./install.sh               # or: ./install.sh --user   (~/.local/bin, no root)
sudo ffind --stats -c x    # build the indexes once
./install.sh --service     # optional: root daemon, so `ffind` works without sudo
./install.sh --tray        # optional: tray search app (needs Qt 6 dev packages)
```

Requires Linux and a Rust toolchain ([rustup.rs](https://rustup.rs)). Reading the disks
needs root (or, for ext4, `./install.sh --setcap` on a single-user machine). Without
it, `ffind` still works, using the parallel walk.

## Documentation

- [USAGE.md](USAGE.md): user guide covering patterns, options, advanced examples, how
  it works, the daemon, permissions
- [PLAN.md](PLAN.md): design notes (ext4 on-disk format, the jbd2 journal, and plans
  for XFS)
- `ffind --help`

## Repository layout

| Crate | What |
|---|---|
| [`crates/ffind`](crates/ffind) | the CLI: index, cursors, glob matcher, walker, output |
| [`crates/ffind-tray`](crates/ffind-tray) | the tray search app (Rust + QML) |
| [`crates/ext4`](crates/ext4) | read-only ext4 + jbd2 parser |
| [`crates/zfs`](crates/zfs) | read-only OpenZFS on-disk parser with birth-txg change traversal |
| [`crates/btrfs`](crates/btrfs) | btrfs tree-search reader with a transaction-id cursor |
| [`crates/ext4scan`](crates/ext4scan), [`crates/zfsscan`](crates/zfsscan) | debugging tools: dump a namespace from raw metadata |

[![CI](https://github.com/JasonDictos/ffind-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/JasonDictos/ffind-rs/actions/workflows/ci.yml)

Tests, all compared against `find`, and all run by CI on every push:

- `tests/live.sh <ext4|zfs|btrfs>`: the stress test. On real mounted filesystems
  (11 ext4, 6 ZFS and 5 btrfs format variants) it applies seeded random churn
  (`tests/churn.py`: creates, renames, moved subtrees, deletes, hardlinks, names with
  spaces, newlines, Unicode and glob characters) and compares the whole tree with
  `find` after every round. It also covers a 20,000-file burst, remounting, a torn
  change log, forced compaction, a wrapping ext4 journal, and searches running while
  the tree changes. Needs root. A failure prints the seed that reproduces it.

- `tests/oracle.sh`: the raw ext4 parser on 12 mkfs feature variants (no root needed).
- `tests/e2e.sh`: 36 query, index, journal and sweep scenarios on ext4 images (no root needed).
- `tests/daemon.sh`: 22 checks of the query socket as an ordinary user (needs root to
  start the daemon): filtering, the trusted group, Ctrl-C, concurrent clients.
- `tests/btrfs.sh`: 28 checks on throwaway loop images (needs root and a kernel with
  btrfs): RAID1, nested subvolumes, snapshots, a subvolume mounted on its own, renames,
  moves, deletes, a 30k-entry directory.
- `tests/zfs.sh`: 50 checks on throwaway file-backed pools (needs root): seven pool
  layouts, a degraded RAID-Z, child datasets, renames, moved trees, deletes, rollback.

## Related projects

[Everything](https://www.voidtools.com/) (Windows), [plocate](https://plocate.sesse.net/),
[mlocate](https://pagure.io/mlocate), [fd](https://github.com/sharkdp/fd),
[ripgrep](https://github.com/BurntSushi/ripgrep) (contents, not names),
[FSearch](https://github.com/cboxdoerfer/fsearch), [ANGRYsearch](https://github.com/DoTheEvo/ANGRYsearch).

## License

[MIT](LICENSE)
