# fe

Instant file-name search for Linux. ext2/3/4 filesystems are read straight from their
metadata (inode tables and directory blocks) and kept current through a cursor on the
ext4 journal. Every other filesystem falls back to a parallel directory walk, which is
already much faster than `find`.

```
fe [OPTIONS] <NAME>            search every indexed filesystem
fe [OPTIONS] <PATH>            list PATH (-r: everything below it)
fe [OPTIONS] <PATH> <NAME>     search in PATH (-r: and below)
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
| ext2/3/4 | Reads all inode tables (bitmap-guided) and directory blocks in parallel from the block device, then saves the index (`/var/cache/fe/<uuid>.idx` as root, otherwise `~/.cache/fe/`) | Follows the jbd2 journal from the saved cursor and re-reads only the directories whose inodes were logged since. If the journal wrapped past the cursor, or after a remount, it re-checks every directory inode's mtime/ctime instead |
| Everything else, or ext4 without permission | Parallel `getdents` walk with work stealing; never crosses mounts or follows symlinks | Same |

- Output streams as results are found, from all filesystems at once. Use `-s` to sort.
- Changes become visible once ext4 commits its journal (every 5 s by default, `commit=`
  mount option).
- Directories ext4's checksums reject (for example torn by a concurrent write) are
  retried, then read with `getdents` through the mount.
- Results are filtered to directories the calling user can read (`access(2)`), unless
  you run it as root.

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
sudo fe --status      # index sizes, saved journal cursor, what the next run will do
sudo fe --stats foo   # per-filesystem timings: load, catch-up mode, search
```
