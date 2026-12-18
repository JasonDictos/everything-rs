# fe: find everything, instantly (Linux)

**`fe` is a blazing-fast file search CLI for Linux, written in Rust.** It's a `find`, `locate`,
`mlocate` and `plocate` alternative that works like [voidtools Everything](https://www.voidtools.com/)
on Windows. Instead of the NTFS MFT, it reads **ext4 metadata straight from the block device** and
keeps an on-disk index current by following the **ext4 (jbd2) journal**. You need no daemon, no
`updatedb` cron job and no inotify watches, and results are never stale.

*Fe is iron, the stuff rust is made of. It finds files.*

```sh
fe nginx.conf                 # where is it, on any disk
fe -a '*.pdf' -n 20           # first 20 PDFs, case-insensitive
fe ~/src '*.rs' -r -c         # count Rust files under ~/src
fe 'include/**/ssl.h'         # path globs with **
fe --size +1G -l -s '*'       # every file over 1 GiB
fe --mtime -15m -t f '*'      # files changed in the last 15 minutes
```

## Why

| | `fe` | `find` | `locate` / `plocate` | `fd` |
|---|---|---|---|---|
| Name search over 4.8M files | **0.05 s** | 2.4 s | fast | walks the tree |
| Sees files created a moment ago | **yes** (journal cursor + commit nudge) | yes | no (until `updatedb`) | yes |
| Background daemon or cron | **none** | none | `updatedb` cron | none |
| Works on any filesystem | yes (parallel walk fallback) | yes | yes | yes |

Measured on a desktop with 4.8M files on two NVMe ext4 filesystems. The first full index
build took 6.5 s; after that, catching up on 50,000 new files took 28 ms. See
[USAGE.md](USAGE.md#how-it-works).

## Features

- **Raw ext4 indexing**: parallel, bitmap-guided reads of inode tables and directory
  blocks (extents, htree, inline data, `metadata_csum` verified). ext2 and ext3 work too.
- **Journal cursor**: each run resumes from the last jbd2 transaction it saw and re-reads
  only the directories that changed. It falls back to an mtime/ctime sweep if the journal wrapped.
- **On-disk database, no daemon**: an mmap'd base index plus an append-only, CRC-checked change log,
  compacted automatically.
- **Globs and path globs**: `*.rs`, `IMG_????.jpg`, `src/**/*.h`, `/home/*/.ssh/id_*`, plus
  `-a` for case-insensitive and Unicode-aware matching.
- **find-style filters**: type (`-t f d l`), size, mtime, exact name, limit, sort,
  NUL-separated output for `xargs -0`.
- **Streaming, parallel output** from every filesystem at once.
- **Fallback for everything else** (ZFS, XFS, btrfs, NFS, FAT): a work-stealing parallel
  `getdents` walker, typically 5-15x faster than `find`.
- **Safe for multi-user systems**: results are filtered by what the calling user can read,
  and root's database is kept at mode 0600.
- **Small**: pure Rust with 3 dependencies (`libc`, `memchr`, `memmap2`). The `ext4` parser
  crate has none.

## Install

```sh
git clone https://github.com/JasonDictos/fe && cd fe
./install.sh            # or: ./install.sh --user   (~/.local/bin, no root)
sudo fe --stats -c x    # build the index once
```

Requires Linux and a Rust toolchain ([rustup.rs](https://rustup.rs)). Reading the block
device needs root, or `./install.sh --setcap` on a single-user machine. Without either,
`fe` still works, using the parallel walk.

## Documentation

- [USAGE.md](USAGE.md): user guide covering patterns, options, advanced examples, how
  it works, permissions
- [PLAN.md](PLAN.md): design notes (ext4 on-disk format, the jbd2 journal, and plans
  for btrfs, XFS, ZFS and a GUI or tray front end)
- `fe --help`

## Repository layout

| Crate | What |
|---|---|
| [`crates/fe`](crates/fe) | the CLI: index, journal catch-up, glob matcher, walker, output |
| [`crates/ext4`](crates/ext4) | zero-dependency, read-only ext4 + jbd2 parser |
| [`crates/ext4scan`](crates/ext4scan) | debugging tool: dump an ext4 namespace from raw metadata |

Tests: `tests/oracle.sh` checks the raw parser against `find` on 12 mkfs feature
variants. `tests/e2e.sh` runs 31 end-to-end index, journal and sweep scenarios on ext4 images.
Neither needs root.

## Related projects

[Everything](https://www.voidtools.com/) (Windows), [plocate](https://plocate.sesse.net/),
[mlocate](https://pagure.io/mlocate), [fd](https://github.com/sharkdp/fd),
[ripgrep](https://github.com/BurntSushi/ripgrep) (contents, not names),
[FSearch](https://github.com/cboxdoerfer/fsearch), [ANGRYsearch](https://github.com/DoTheEvo/ANGRYsearch).

## License

[MIT](LICENSE)
