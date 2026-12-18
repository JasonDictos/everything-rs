# ffind user guide

Instant file-name search for Linux. ext2/3/4, ZFS and btrfs filesystems are indexed
from their own metadata and kept current through a cursor on each one's change record:
the ext4 journal, ZFS transaction groups, and btrfs transaction ids. Every other
filesystem falls back to a parallel directory walk, which is already much faster than
`find`.

```
ffind [OPTIONS] <NAME>            search every indexed filesystem
ffind [OPTIONS] <PATH>            list PATH (-r: everything below it)
ffind [OPTIONS] <PATH> <NAME>     search in PATH (-r: and below)
```

## Install

```sh
git clone https://github.com/JasonDictos/ffind-rs && cd ffind-rs
./install.sh                 # builds with cargo, installs to /usr/local/bin (sudo if needed)
./install.sh --user          # or into ~/.local/bin without root
./install.sh --setcap        # also grant cap_dac_read_search (single-user machines)
./install.sh --service       # also install and start the index daemon (optional)
./install.sh --uninstall
```

The installer needs a Rust toolchain ([rustup.rs](https://rustup.rs)). On a system with
an older toolchain (before Rust 1.89), update it or use `./install.sh --prebuilt FILE`
with a binary built elsewhere.

First run as root builds the index (about 1–2 s per million files); every run after
that reads it and catches up from the journal in milliseconds:

```sh
sudo ffind --stats -c zzz       # build the index now, show timings
sudo ffind passwd
```

## Patterns

| You type | Meaning | Example match |
|---|---|---|
| `Makefile` | the whole name, as with `find -name` | `Makefile` only (`-a`: also `makefile`) |
| `'*readme*'` | contains | `README.md` (with `-a`), `old-readme.txt` |
| `'*.rs'`, `'IMG_????.jpg'`, `'[0-9]*'` | glob over the whole name | `main.rs` |
| `'src/*.rs'` | path glob, contains `/`; matches a path suffix on component boundaries, and `*` stays inside one component | `/home/me/proj/src/main.rs` |
| `'include/**/ssl.h'` | `**` spans any number of directories, including zero | `/usr/include/openssl/ssl.h` |
| `'/etc/*/*.conf'` | leading `/` anchors the pattern to the absolute path | `/etc/nginx/nginx.conf` |

Use `-a` for case-insensitive matching. ASCII uses a fast path; Unicode names are folded
correctly (`-a 'ÜBER*'` matches `über.txt`). Quote globs so the shell doesn't expand them.

## Options

```
-r  recurse below PATH         -a  ignore case
-t  type: file dir link        -l  long (type size mtime path)
    (or f d l b c p s)
-n  limit                      -s  sort by path         -c  count only
-0  NUL-separated              -I  indexed filesystems only (don't walk the others)
--size +1G | -10k | 4096       --mtime -15m | +30d (units s m h d w; default d)
--no-index  --rebuild  --status  --stats  -j N threads  -q quiet
--no-sync  --sync-wait MS     skip / bound the commit nudge
--watch SECS                  daemon mode: keep every index current (see below)
```

Short flags combine: `-rat f`, `-ran 20`.

## Everyday examples

```sh
ffind nginx.conf                    # where is it, on any disk
ffind -a '*.pdf' -n 20              # first 20 PDFs, any case
ffind /etc                          # list /etc (from the index, no readdir)
ffind /etc '*host*'                 # names containing "host", directly in /etc
ffind ~/src '*.rs' -r -c            # how many Rust files under ~/src
vim "$(ffind -n1 Cargo.toml)"       # open the first match
```

## Advanced use cases

**Find all build junk taking up space**

```sh
ffind -t d node_modules             # every node_modules directory
ffind -t d target -l                # every Rust target/ dir
ffind --size +1G -l -s '*'          # every file over 1 GiB, sorted by path
ffind -0 -t f '*.orig' | xargs -0 rm   # delete leftover merge files
```

**Find what changed recently.** The index tracks directories, and `--mtime` stats only
the candidates:

```sh
ffind --mtime -15m -t f '*'         # files modified in the last 15 minutes
ffind ~ -r --mtime -1d '*.conf'     # configs you touched today
ffind /var/log -r --mtime +30d '*.gz' -l   # old rotated logs
```

**Audit sensitive files**

```sh
ffind -a '*.kdbx'                   # password databases
ffind .env -l                       # stray .env files, with mtimes
ffind -t f authorized_keys -l
```

**Code-base navigation**

```sh
ffind 'include/**/openssl/*.h'      # headers in any include tree
ffind -s '*.desktop' | fzf          # pick a launcher entry interactively
ffind ~/src -r Cargo.toml | xargs -n1 dirname   # every Rust workspace
ffind -c '*.so'                     # how many shared libraries are installed
```

**Compose with other tools**

```sh
ffind -0 '*.jpg' | xargs -0 exiftool -DateTimeOriginal
ffind -t f '*.log' --size +100M -0 | xargs -0 du -h | sort -h
ffind Dockerfile | while read -r f; do grep -l 'FROM alpine' "$f"; done
```

**XFS, USB disks, /tmp and other non-indexed filesystems**

A global search walks them in parallel, alongside the indexes. Network, overlay and
pseudo filesystems are only searched when you give a path inside them.

```sh
ffind -a 'invoice*2025*'            # indexed ext4 and ZFS + a walk of everything else
ffind -I -a 'invoice*2025*'         # the instant indexes only
ffind /mnt/nfs -r '*.iso'           # a path on any filesystem is walked
```

## How it works

| Filesystem | First run | Later runs |
|---|---|---|
| ext2/3/4 | Reads all inode tables (bitmap-guided) and directory blocks in parallel straight from the block device, then saves an on-disk database | Opens the database with `mmap` (under 2 ms), follows the jbd2 journal from the saved cursor, and re-parses only the directory blocks the journal logged |
| ZFS (as root) | Finds the pool's disks by their labels, takes the newest uberblock, and reads the dataset's object table and every directory (ZAP object) in parallel from the disks | Walks the object table from the newest uberblock, skipping every block not born after the saved transaction group, and reads only the directory blocks born since |
| btrfs (as root) | Reads every directory of the mounted subvolume through the kernel's tree-search ioctl, breadth-first and in parallel | Asks the same ioctl for tree leaves written since the saved transaction id, and updates only the entries in them |
| Everything else (XFS, NFS, ...), or no permission to read the disks | Parallel `getdents` walk with work stealing; never crosses mounts or follows symlinks | Same |

**No daemon needed.** Each run keeps the database current by itself:

- `<uuid>.db` is the base index, searched in place through `mmap`.
- `<uuid>.log` is an append-only change log (CRC-checked records: changed directories
  with their new contents, removed directories, and the journal cursor). Each run
  replays it, appends what it caught up on, and folds it back into a new base once it
  grows past 1/8 of the base. A torn tail from a crash is ignored.
- Databases live in `/var/cache/ffind/` (root, mode 0600) or `~/.cache/ffind/`.
- **Commit nudge:** ext4 only writes its journal every 5 s. To see files created a moment
  ago, `ffind` asks each filesystem to commit before searching and waits up to 100 ms
  (`--sync-wait MS`, or `--no-sync` to skip). If the commit takes longer, the search uses
  the last committed state, and changes appear after the next commit. Through the
  daemon, commits are grouped: one runs at a time per filesystem, and searches that
  arrive meanwhile share the next. The tray app doesn't ask at all.
- **Journal wrapped or untrusted cursor:** if more was written than the journal holds
  since the last run, or the filesystem was checked or resized, `ffind` instead re-checks
  every directory inode's mtime/ctime (a "sweep", about 1 s) and continues from there.
  A plain remount or reboot keeps the cursor.
- **ZFS cursor:** ZFS has no journal to replay, but every block pointer records the
  transaction group (txg) it was born in, and each committed txg ends in a checksummed
  uberblock. The saved txg is the cursor. A block that was freed and reused while being
  read fails its checksum, and `ffind` starts again from a newer uberblock.
  - Supported: stripes, mirrors, RAID-Z1/2/3 (also degraded: missing data is rebuilt
    from parity), child datasets, LZ4/LZJB/ZLE or no compression, large dnodes.
  - Not decoded: encrypted datasets, gang blocks, and zstd- or gzip-compressed
    metadata. Affected directories are listed through the mount instead. Expanded
    RAID-Z and dRAID pools fall back to walking.
  - On ZFS, `sync` only commits the intent log, so the commit nudge there is
    `zpool sync` (it forces the txg out, about 20-40 ms on SSDs).
  - `zfs rollback` and `zfs receive -F` are detected, and the index is rebuilt.
  - Datasets on spinning disks: the first build seeks a lot (47 s for 800k files on a
    degraded RAID-Z2 here), and every search reads the labels and nudges the pool, which
    wakes sleeping disks. Use `--no-sync`, or give a path elsewhere, to avoid that.
- **btrfs cursor:** every btrfs tree node records the transaction that last wrote it,
  and a tree search with a minimum transaction id never descends into older nodes
  (`btrfs subvolume find-new` works the same way). The saved transaction id is the
  cursor. A changed directory is recognised by its inode's change counter and
  timestamps, and re-read whole.
  - It goes through the kernel, not the raw disk, so every RAID profile, multi-device
    layout and checksum type works.
  - btrfs keeps recent directory updates in memory until a commit, so a search first
    asks for a commit of the metadata (not the file data, which `syncfs` would also
    flush). That matters with a long `commit=` mount option.
  - Each mounted subvolume has its own index. Subvolumes and snapshots nested inside
    one (not mounted separately) are listed, and their contents are walked.
  - A directory with 100k+ entries that changes constantly (a browser cache) is
    re-read on each search, which costs tens of milliseconds.
- **Entry-level updates:** every index entry records where in its directory it lives
  (the directory block on ext4, the name-table block on ZFS, the entry's index number
  on btrfs). A catch-up reads only the pieces of a directory that changed and replaces
  exactly the entries that lived in them, so one new file in a directory of 100,000
  costs a couple of block reads. btrfs deletions leave no item behind: they are found
  by probing the gaps around the changed leaves, and the result is checked against the
  directory's size, which btrfs keeps equal to twice the total length of its names. A
  mismatch, or anything unusual, falls back to reading the directory whole.
- Output streams as results are found, from all filesystems at once. Use `-s` to sort.
- Directories that ext4's checksums reject (for example torn by a concurrent write) are
  retried, then read through the mount with `getdents`.
- Results are filtered to directories the calling user can read (`access(2)`), unless
  you run it as root.

Typical numbers on a desktop with 4.8M files on two NVMe ext4 filesystems, 1.4M on an
8-SSD ZFS stripe and 0.8M on a degraded RAID-Z2 pool of hard drives:

| | ffind | find |
|---|---|---|
| First index build, ext4 (4.8M files) | 6.5 s | - |
| First index build, ZFS on SSDs (1.4M files) | 2.0 s | - |
| First index build, ZFS RAID-Z2 on HDDs (0.8M files) | 47 s | - |
| Name search, all five filesystems, warm (`ffind '*passwd*'`, 4125 hits) | 0.06-0.08 s | not measured |
| First index build, btrfs `/home` on NVMe (4.4M files, second machine) | 0.8 s | - |
| ext4 catch-up after creating 50,000 files | 28 ms | - |
| ZFS catch-up after a few changes | 3-6 ms (plus ~40 ms for the nudge) | - |
| Unprivileged fallback walk of the ext4 filesystems | 0.16 s (cached) | 2.4 s |

### Watching changes

`sudo ffind --follow [PATH] [NAME]` prints changes as each poll finds them:

```text
+ /home/me/report.txt                created
> /home/me/report.txt -> /home/me/final.txt   renamed
- /home/me/old/                      deleted (a deleted tree lists its contents too)
```

It compares the index before and after each poll (every second, `--watch SECS` to
change it), so a file that is created and deleted between two polls never appears.
It doesn't force commits, so a change shows up once the filesystem commits it by itself
(seconds on ext4 and ZFS, up to the `commit=` interval on btrfs); `--sync-wait MS`
makes each poll force one.
A rename is reported as one line when the inode is known to be older than the poll
(ext4 and ZFS reuse inode numbers); on 128-byte ext inodes, which have no creation
time, it shows as a deletion and a creation.

### Daemon mode

`ffind --watch SECS`, run as root, does two things:

- **Keeps the indexes current.** It runs the catch-up in a loop for every indexed
  filesystem, polling the ext4 journal, the ZFS uberblocks and the btrfs transaction id. It
  never forces a commit, and an idle poll costs a few small reads.
- **Answers searches from any user** on the Unix socket `/run/ffind.sock`. When you run
  `ffind` without root it sends its arguments there, and the results are written
  straight to your terminal or pipe. If no daemon is running, `ffind` walks instead.

Who sees what through the daemon:

| Caller | Results |
|---|---|
| Default | Each user sees only what they could have listed themselves: every directory from the search root down must be readable to them. Root sees everything |
| `FFIND_GROUP=name` set for the daemon | Members of that group see every name in the index, like Everything's service on Windows; everyone else as above |
| `FFIND_GROUP=*` | Every local user sees every name. Only sensible on a single-user machine |

The daemon keeps every index loaded in memory. Each query runs in a worker process
forked from it, so the worker starts with the indexes already there: nothing to reopen
and no log to replay. It tops them up with whatever changed since the daemon's last
poll (after the commit nudge; `--no-sync` skips that and is faster), then switches to
the calling user for good, before it looks at the arguments. So `stat` details
(`-l`, `--size`, `--mtime`) and walks of non-indexed filesystems are always limited to
what that user can reach, whatever `FFIND_GROUP` says. Set it in the unit file (see
`contrib/ffind.service`) and restart the service.

```sh
./install.sh --service           # installs contrib/ffind.service (polls every 2 s)
ffind passwd                     # no sudo needed from here on
ffind --status                   # daemon, databases and cursors
journalctl -u ffind              # what it did
sudo ffind --watch 1 --stats     # or run it in a terminal and watch the changes
```

The daemon is optional: as root, `ffind` reads the indexes itself.

### Tray app

`ffind-tray` is a small Qt 6 search box that lives in the system tray and runs `ffind`
as you type. It works best with the daemon running, since it searches as you.

```sh
./install.sh --service --tray    # daemon + tray app, started at login
ffind-tray                       # open it now
ffind-tray --toggle              # show or hide the running one: bind this to a shortcut
```

- Type a name, a glob (`*.pdf`) or a path glob (`src/**/*.rs`). Results appear as you
  type: the best 500 are shown, exact names and your own files first.
- **Enter** opens the selected file, **Ctrl+Enter** shows it in the file manager,
  **Ctrl+C** copies its path, **Esc** hides the window. Right-click for the same actions.
- Filter to files or folders, and switch on "Match case", next to the search box.
- Click the tray icon to show or hide the window. Closing the window keeps the app in
  the tray; quit from the tray menu or with Ctrl+Q.

Building it needs the Qt 6 development packages and a C++ compiler (the installer lists
them if the build fails). It is written in Rust with [cxx-qt](https://github.com/KDAB/cxx-qt)
and QML, in `crates/ffind-tray`.

### Testing

```sh
tests/oracle.sh                  # ext4 parser against find, on images (no root)
tests/e2e.sh                     # ext4 index, journal and sweep scenarios (no root)
tests/live.sh ext4               # stress test on mounted filesystems (root):
tests/live.sh zfs                #   random churn, compared with find every round
tests/live.sh btrfs
LIVE_SEED=7 LIVE_ONLY=raidz1 tests/live.sh zfs    # reproduce one variant with a seed
tests/zfs.sh; tests/btrfs.sh; tests/daemon.sh     # scenario suites (root)
```

### Removable disks and images

Filesystems on USB disks, removable media, loop devices and network block devices are
walked, not indexed: their metadata may have been crafted by whoever made them, and the
index readers run as root. Set `FFIND_INDEX_REMOVABLE=1` (for the daemon, in its unit
file) to index them anyway.

### Permissions

Reading the block device needs root, or the capability:

```sh
sudo setcap cap_dac_read_search+ep "$(command -v ffind)"
```

With the capability, a normal user gets the instant index, and results are still
filtered by what that user can read. The index file in `~/.cache` holds every name on
the filesystem, though, so only use capability mode on a single-user machine. Multi-user
systems should run it as root, which keeps the index root-only (0600) in `/var/cache`.

Without either, ext4 is walked, which is still parallel and typically several times
faster than `find`.

ZFS and btrfs need root: ZFS reads the pool's member disks directly, and the btrfs
tree-search ioctl is root-only. For a non-root user without the daemon they are treated
like any other non-indexed filesystem (walked when you
give a path in it, or with `-A`).

### Status

```sh
sudo ffind --status      # database sizes, journal cursor, what the next run will do
sudo ffind --stats foo   # per-filesystem timings: open, nudge, catch-up, search
sudo ffind --rebuild -c x   # throw the database away and rebuild it
```
