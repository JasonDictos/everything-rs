# fe user guide

Instant file-name search for Linux. ext2/3/4 filesystems are read straight from their
metadata (inode tables and directory blocks) and kept current through a cursor on the
ext4 journal. Every other filesystem falls back to a parallel directory walk, which is
already much faster than `find`.

```
fe [OPTIONS] <NAME>            search every indexed filesystem
fe [OPTIONS] <PATH>            list PATH (-r: everything below it)
fe [OPTIONS] <PATH> <NAME>     search in PATH (-r: and below)
```

## Install

```sh
git clone https://github.com/JasonDictos/fe && cd fe
./install.sh                 # builds with cargo, installs to /usr/local/bin (sudo if needed)
./install.sh --user          # or into ~/.local/bin without root
./install.sh --setcap        # also grant cap_dac_read_search (single-user machines)
./install.sh --uninstall
```

The installer needs a Rust toolchain ([rustup.rs](https://rustup.rs)). On a system with
an older toolchain, `cargo install --path crates/fe` works too.

First run as root builds the index (about 1–2 s per million files); every run after
that reads it and catches up from the journal in milliseconds:

```sh
sudo fe --stats -c zzz       # build the index now, show timings
sudo fe passwd
```

## Patterns

| You type | Meaning | Example match |
|---|---|---|
| `readme` | substring of the name | `README.md` (with `-a`), `old-readme.txt` |
| `-x Makefile` | exact whole name | `Makefile` only |
| `'*.rs'`, `'IMG_????.jpg'`, `'[0-9]*'` | glob over the whole name | `main.rs` |
| `'src/*.rs'` | path glob, contains `/`; matches a path suffix on component boundaries, and `*` stays inside one component | `/home/me/proj/src/main.rs` |
| `'include/**/ssl.h'` | `**` spans any number of directories, including zero | `/usr/include/openssl/ssl.h` |
| `'/home/*/.ssh/id_*'` | leading `/` anchors the pattern to the absolute path | `/home/alice/.ssh/id_ed25519` |

Use `-a` for case-insensitive matching. ASCII uses a fast path; Unicode names are folded
correctly (`-a 'ÜBER*'` matches `über.txt`). Quote globs so the shell doesn't expand them.

## Options

```
-r  recurse below PATH         -a  ignore case          -x  exact name
-t  types: f d l b c p s       -l  long (type size mtime path)
-n  limit                      -s  sort by path         -c  count only
-0  NUL-separated              -A  also walk non-indexed filesystems (zfs, xfs, ...)
--size +1G | -10k | 4096       --mtime -15m | +30d (units s m h d w; default d)
--no-index  --rebuild  --status  --stats  -j N threads  -q quiet
--no-sync  --sync-wait MS     skip / bound the journal commit nudge
```

Short flags combine: `-rat f`, `-ran 20`.

## Everyday examples

```sh
fe nginx.conf                    # where is it, on any disk
fe -a '*.pdf' -n 20              # first 20 PDFs, any case
fe /etc                          # list /etc (from the index, no readdir)
fe /etc host                     # names containing "host", directly in /etc
fe ~/src '*.rs' -r -c            # how many Rust files under ~/src
vim "$(fe -x -n1 Cargo.toml)"    # open the first exact match
```

## Advanced use cases

**Find all build junk taking up space**

```sh
fe -t d -x node_modules          # every node_modules directory
fe -t d -x target -l             # every Rust target/ dir
fe --size +1G -l -s '*'          # every file over 1 GiB, sorted by path
fe -0 -t f '*.orig' | xargs -0 rm   # delete leftover merge files
```

**Find what changed recently.** The index tracks directories, and `--mtime` stats only
the candidates:

```sh
fe --mtime -15m -t f '*'         # files modified in the last 15 minutes
fe ~ -r --mtime -1d '*.conf'     # configs you touched today
fe /var/log -r --mtime +30d '*.gz' -l   # old rotated logs
```

**Audit sensitive files**

```sh
fe '/home/*/.ssh/id_*'           # every user's private SSH keys (as root)
fe -a '*.kdbx'                   # password databases
fe -x .env -l                    # stray .env files, with mtimes
fe -t f -x authorized_keys -l
```

**Code-base navigation**

```sh
fe 'include/**/openssl/*.h'      # headers in any include tree
fe -s '*.desktop' | fzf          # pick a launcher entry interactively
fe ~/src -r -x Cargo.toml | xargs -n1 dirname   # every Rust workspace
fe -c '*.so'                     # how many shared libraries are installed
```

**Compose with other tools**

```sh
fe -0 '*.jpg' | xargs -0 exiftool -DateTimeOriginal
fe -t f '*.log' --size +100M -0 | xargs -0 du -h | sort -h
fe -x Dockerfile | while read -r f; do grep -l 'FROM alpine' "$f"; done
```

**Include ZFS, XFS, USB disks and other non-indexed filesystems**

```sh
fe -A -a 'invoice*2025*'         # indexed ext4 + walk everything else
fe /SsdArray -r '*.iso'          # a path on ZFS is walked automatically
```

## How it works

| Filesystem | First run | Later runs |
|---|---|---|
| ext2/3/4 | Reads all inode tables (bitmap-guided) and directory blocks in parallel straight from the block device, then saves an on-disk database | Opens the database with `mmap` (under 2 ms), follows the jbd2 journal from the saved cursor, and re-reads only the directories whose inodes were logged since |
| Everything else (ZFS, XFS, btrfs, NFS, ...), or ext4 without permission | Parallel `getdents` walk with work stealing; never crosses mounts or follows symlinks | Same |

**No daemon.** Each run keeps the database current by itself:

- `<uuid>.db` is the base index, searched in place through `mmap`.
- `<uuid>.log` is an append-only change log (CRC-checked records: changed directories
  with their new contents, removed directories, and the journal cursor). Each run
  replays it, appends what it caught up on, and folds it back into a new base once it
  grows past 1/8 of the base. A torn tail from a crash is ignored.
- Databases live in `/var/cache/fe/` (root, mode 0600) or `~/.cache/fe/`.
- **Commit nudge:** ext4 only writes its journal every 5 s. To see files created a moment
  ago, `fe` starts a detached `syncfs()` before searching and waits up to 100 ms for it
  (`--sync-wait MS`, or `--no-sync` to skip). Without it, changes appear after the next
  commit.
- **Journal wrapped or untrusted cursor:** if more was written than the journal holds
  since the last run, or the filesystem was checked or resized, `fe` instead re-checks
  every directory inode's mtime/ctime (a "sweep", about 1 s) and continues from there.
  A plain remount or reboot keeps the cursor.
- Output streams as results are found, from all filesystems at once. Use `-s` to sort.
- Directories that ext4's checksums reject (for example torn by a concurrent write) are
  retried, then read through the mount with `getdents`.
- Results are filtered to directories the calling user can read (`access(2)`), unless
  you run it as root.

Typical numbers on a desktop with 4.8M files on two NVMe ext4 filesystems:

| | fe | find |
|---|---|---|
| First index build | 6.5 s | - |
| Name search, warm (`fe passwd`, 3705 hits) | 0.05 s | 2.4 s (page cache warm) |
| Catch up after creating 50,000 files | 28 ms | - |
| Unprivileged fallback walk of everything | 0.16 s (cached) | 2.4 s |

### Permissions

Reading the block device needs root, or the capability:

```sh
sudo setcap cap_dac_read_search+ep "$(command -v fe)"
```

With the capability, a normal user gets the instant index, and results are still
filtered by what that user can read. The index file in `~/.cache` holds every name on
the filesystem, though, so only use capability mode on a single-user machine. Multi-user
systems should run it as root, which keeps the index root-only (0600) in `/var/cache`.

Without either, ext4 is walked, which is still parallel and typically several times
faster than `find`.

### Status

```sh
sudo fe --status      # database sizes, journal cursor, what the next run will do
sudo fe --stats foo   # per-filesystem timings: open, nudge, catch-up, search
sudo fe --rebuild -c x   # throw the database away and rebuild it
```
