# everything-linux — Design & Implementation Plan

> **Status (2026-12-17):** the `ffind` CLI is built and measured on live filesystems
> (see `USAGE.md`). What exists:
> - ext4: raw index with a jbd2 journal cursor plus sweep fallback.
> - ZFS: raw pool reader (stripes, mirrors, RAID-Z, degraded) with a transaction-group
>   cursor based on block birth txgs. This replaces the ZFS section below, which
>   planned to use fanotify and `zfs diff`.
> - btrfs: per-subvolume index read through the tree-search ioctl, with a transaction-id
>   cursor (the btrfs section below planned this). Nested subvolumes are walked.
> - A root daemon with a query socket (`ffind --watch`) and a Qt tray app (`ffind-tray`).
> - An mmap'd on-disk database with an append-only change log, a commit nudge
>   (`syncfs` on ext4, `zpool sync` on ZFS), and an optional `--watch` daemon that polls
>   the journals. fanotify is not used anywhere.
> - Streaming parallel output and a work-stealing walk fallback for other filesystems.
> - Tests: `tests/oracle.sh`, `tests/e2e.sh` (no root); `tests/zfs.sh`, `tests/btrfs.sh`
>   and `tests/daemon.sh` (root).
>
> Still open: reading the ZFS intent log for sub-txg freshness without `zpool sync`,
> zstd/gzip/encrypted ZFS metadata, an XFS backend, indexing nested btrfs subvolumes
> instead of walking them, and answering queries from the daemon's memory.

A Linux counterpart to voidtools **Everything**: instant filename search across every
local filesystem. It gets its speed the way Everything does, by reading filesystem
metadata structures directly and following a change feed, not by walking directories.

---

## 1. What Everything does, and why it is fast

### 1.1 Features users actually value

| Feature | Notes |
|---|---|
| Results as you type | Results update on every keystroke, even with 1M–10M+ files indexed |
| First index in seconds | About 1M files/sec on NTFS, from a cold start |
| Real-time updates | Creates, deletes and renames show up immediately |
| Picks up where it left off | After a reboot or service restart it catches up without a full rescan |
| Small footprint | About 75 MB RAM per 1M files, near-zero idle CPU |
| Instant sort | Sort by name, path, size, date modified or date created with no delay |
| Query language | Wildcards, `"phrases"`, `|` OR, `!` NOT, `< >` grouping, `regex:`, `case:`, `path:`, `wholeword:` |
| Functions/filters | `ext:`, `size:>1gb`, `dm:today`, `dupe:`, `empty:`, `parent:`, `child:`, `depth:`, `content:` (slow path), macros like `audio:` and `video:` |
| Service + client split | A privileged service reads raw volumes; the UI runs unprivileged and talks to it over IPC |
| Integration | `es.exe` CLI, SDK/IPC API, built-in HTTP/ETP server, bookmarks, file lists (EFU), multiple instances |
| Non-NTFS fallback | "Folder indexing": periodic rescans for FAT, ReFS and network shares |
| 1.5 extras | Folder sizes, property indexing, optional content indexing |

### 1.2 The low-level tricks behind it

1. **Read the MFT directly.** Everything opens `\\.\C:` and reads the NTFS Master File
   Table, either through `FSCTL_ENUM_USN_DATA` or by reading `$MFT` raw. Each MFT record
   already holds the file's **name and parent reference**. That turns the work into one
   sequential, bandwidth-bound read, with no per-directory seeks and no per-file syscalls.
2. **Follow the USN Change Journal.** `FSCTL_READ_USN_JOURNAL` is a persistent, ordered
   log of every namespace change. Everything stores `(JournalID, lastUSN)`. On restart it
   replays only what changed, and falls back to a full rescan only if the journal wrapped
   or was recreated.
3. **Keep the index tiny.** Each file stores only its name, a parent index and a few
   optional fields (size, dates). Full paths are rebuilt by walking up the parents. Names
   sit in one contiguous buffer.
4. **Brute-force scan instead of an inverted index.** A substring search runs a
   multi-threaded, SIMD-friendly linear scan over the contiguous name buffer. 1M names
   is about 20–30 MB, which scans in milliseconds. That is why arbitrary substrings,
   wildcards and regex all stay fast.
5. **Pre-sorted index arrays.** Sort orders are kept as permutation arrays that are
   updated incrementally, so changing the sort never re-sorts the whole set.

---

## 2. The Linux landscape, and the gap

| Tool | Index method | Real-time? | Gap |
|---|---|---|---|
| `mlocate` / `plocate` | `updatedb` cron walk; plocate uses trigram posting lists | No (stale until the next cron run) | No live updates, CLI only |
| FSearch | Full `readdir` walk at startup or on a schedule | No | Rescans everything, slow on 10M+ files |
| ANGRYsearch | Walk + SQLite | No | Same |
| Baloo / Tracker / Recoll | Content-indexing frameworks, inotify | Partial | Heavy and content-focused; inotify needs one watch per directory and does not scale |

**No Linux tool combines raw-metadata bulk load, a filesystem-wide change feed and a
persistent resume cursor.** That combination is the product.

There is one fundamental difference from Windows: **Linux has no universal MFT or USN
journal**. Every filesystem needs its own backend. The design below treats that as the
central abstraction.

---

## 3. Per-filesystem strategy

Each backend has to provide three things:

- **Bulk load**: enumerate every `(inode, parent inode, name, type, size, times)` as fast
  as possible.
- **Live feed**: report namespace changes in real time while the daemon runs.
- **Resume**: reconcile changes that happened while the daemon was down, without a full
  rescan if possible.

### 3.1 ext4 (your `/` and `/var`): **primary target**

ext4 is the first and main backend. The core and generic layers exist to support it,
and all other filesystems come after v1.

**Bulk load: raw inode tables and directory blocks** (the closest thing to an MFT read)
- Open the block device read-only with **buffered** I/O (not `O_DIRECT`; see the
  coherence trick below) and parse the superblock and group descriptors.
- With `flex_bg` (the default), inode tables for a whole flex group are laid out
  contiguously, so Pass 1 becomes a few long sequential reads.
- **Pass 1:** read the inode tables sequentially. Use `bg_itable_unused` and the
  `INODE_UNINIT` flags to skip empty regions. Collect the directory inodes plus
  size/mtime/ctime/mode/uid/gid for every inode. This is a large sequential read, like
  reading `$MFT`.
- **Pass 2:** read the directory data blocks, sorted by physical block number to keep
  reads near-sequential, and parse the linear and htree entries. This produces
  `(dir_ino → child_ino, name, type)`. Unlike NTFS, ext4 keeps names in directories, not
  in inodes, so this second pass is unavoidable. Extent trees give the block lists.
- Issue the reads through **io_uring** with deep queue depth. Expected speed is
  NVMe-bandwidth-bound, a few seconds for millions of files.
- Implement it with a small, purpose-built read-only ext4 parser in Rust. `libext2fs` is
  the reference and fallback, and also the test oracle.

**Problem: the on-disk state is stale while mounted.** Metadata committed to the jbd2
journal but not yet checkpointed exists only in the journal area.
- **Primary fix: read through the block device's page cache.** ext4 keeps its metadata
  (superblock, group descriptors, bitmaps, inode tables, directory blocks, extent-tree
  blocks) in buffer_heads on the *block device's* address space. A buffered `pread()` on
  `/dev/nvme1n1` therefore returns the kernel's **current in-memory copy**, including
  changes not yet written back or checkpointed. `O_DIRECT` would bypass this and read the
  stale platter state. As a side effect, the scan warms the same cache the kernel uses.
  **Verify in spike (a):** create a file, immediately read its directory block raw, and
  confirm the entry is visible before `sync`.
- **Detecting torn reads:** with `metadata_csum` (the default since e2fsprogs 1.43), every
  inode, directory block (in its tail checksum) and extent block carries a crc32c. A block
  read in the middle of a kernel update fails its checksum, so re-read it, and if it fails
  again fall back to `getdents64` for that directory. This is a free, precise consistency
  check that NTFS readers don't get.
- Fallback for non-csum filesystems or stubborn cases: parse the **jbd2 journal** read-only: descriptor, commit and revoke blocks, plus
  fast-commit tags. Build an in-memory overlay of "newest copy of block N" and read
  through it. This is the same replay logic `e2fsck` and `debugfs logdump` use, applied
  virtually.
- Use the newest jbd2 commit sequence (`s_sequence`) as the snapshot point. Start the live
  feed *before* the bulk load and queue its events, then apply the queued events after
  the load finishes. Any gap that remains is closed by applying those events idempotently.
- Safety net: a debounced `getdents64` re-read of any directory that fails to parse or
  looks inconsistent.

**Live feed: fanotify, filesystem-wide**
- `fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_DFID_NAME | FAN_REPORT_TARGET_FID)`.
- `fanotify_mark(FAN_MARK_ADD | FAN_MARK_FILESYSTEM, FAN_CREATE | FAN_DELETE | FAN_MOVED_FROM | FAN_MOVED_TO | FAN_RENAME | FAN_ONDIR | FAN_ATTRIB | FAN_CLOSE_WRITE, …)`.
- One mark covers the whole superblock, with no per-directory watches (the inotify scaling
  problem goes away). `FAN_RENAME` (5.17+) carries the old and new parent and name in a
  single event, which maps one-to-one onto the USN `RENAME_OLD_NAME`/`RENAME_NEW_NAME`
  pair.
- Events carry the directory **file handle + name**, so a handle maps straight to an
  inode, and therefore to an index entry, with no path resolution.
- Needs `CAP_SYS_ADMIN`.
- Size and mtime changes come from `FAN_CLOSE_WRITE` and `FAN_ATTRIB`, coalesced, followed
  by a `statx` through `open_by_handle_at` when needed.

**Resume: a ctime sweep in place of the USN journal**
- ext4 has no persistent logical change log. jbd2 is a physical, circular journal that is
  checkpointed away.
- Store per volume: superblock UUID, `s_mtime`/`s_wtime`, `s_kbytes_written`, the last
  jbd2 sequence and `max_ctime_seen`.
- Startup check: if the superblock counters are unchanged, nothing changed, so load the
  database and go (zero I/O).
- Otherwise run a **Pass 1 inode-table scan only**, which is fast and sequential. Any
  directory with `ctime > max_ctime_seen` gained, lost or renamed an entry, so re-read
  only those directories' blocks. Inodes whose ctime changed get fresh attributes.
  Inodes that are now free (link count 0 or cleared in the bitmap) are deleted from the
  index.
- This is close to the USN resume experience: the cost is proportional to one inode-table
  read plus the changed directories, not the whole tree.
- Research item: the ext4 **fast-commit** area records logical operations (`ADD_RANGE`,
  `DEL_RANGE`, `LINK`, `UNLINK`, `CREAT`), but it is reset on every full commit. It is
  useful as a hint and cannot be relied on as a source of truth.

**ext4 feature coverage (check `s_feature_*` at mount and refuse unknown incompat bits):**

| Feature | Handling |
|---|---|
| `extents`, `flex_bg`, `64bit`, `huge_file`, `dir_nlink`, `extra_isize` | v1: needed for any modern filesystem |
| `dir_index` (htree), `large_dir` (3-level htree) | v1: the walk ignores htree interior nodes and reads all leaf blocks linearly. Interior nodes look like empty dirents, and the "fake" dirent with `inode=0` covering the block must be skipped |
| `metadata_csum`, `metadata_csum_seed` | v1: verification is the torn-read detector |
| `inline_data` | v1: small dirs and files stored in `i_block` + the `system.data` xattr |
| `sparse_super2`, `bigalloc`, `meta_bg` | v1: affects descriptor and bitmap location math |
| `casefold` (+ `encoding`) | v1: names are stored as given; flag the directory so `case:` semantics match the FS |
| `encrypt` (fscrypt) | Names are ciphertext on disk, so use `getdents` for those dirs when unlocked; otherwise index them as `<encrypted>` |
| `orphan_file`, `fast_commit`, `journal_dev`, `mmp` | Recognised; ignored or used only as resume hints |
| Legacy block-map (non-extent) inodes | Supported (indirect blocks), for old upgraded filesystems |

**Hard parts to budget time for:**
- Extent trees deeper than the in-inode root (huge directories) mean extra block reads.
  Batch them into the sorted Pass 2 queue.
- Hardlinks: one inode can have several `(parent, name)` entries. Directory link counts
  can be 1 (`dir_nlink` overflow), so don't rely on `i_links_count` for directories.
- `..` entries give each directory's parent for free. Use them to cross-check, and to
  re-anchor orphaned subtrees after a partial Pass 2.
- Multiple ext4 filesystems (`/` and `/var` here) each get their own scanner, run
  concurrently because they are on different NVMe devices.
- LVM, dm-crypt and md devices: scan the device that `statmount`/mountinfo reports
  (e.g. `/dev/dm-0`). Its page cache is the one ext4 uses, so the coherence trick still
  holds.

### 3.2 btrfs: the best fit (MFT-like **and** USN-like)

**Bulk load: `BTRFS_IOC_TREE_SEARCH_V2`**
- Walk each subvolume's FS tree through the kernel. That gives consistent, cached reads,
  no raw device access and no staleness problem.
- `INODE_REF` / `INODE_EXTREF` items hold **(parent inode, name)** for each inode, exactly
  like an MFT record's filename attribute. `INODE_ITEM` holds size, times and mode.
  Hardlinks appear as multiple refs.
- Enumerate subvolumes through the ROOT_TREE (`ROOT_ITEM` / `ROOT_REF`). Key the index
  by `(fsid, subvol_id, ino)`.

**Resume: transid (generation) queries**
- Every b-tree item carries the transaction id it was last written in.
  `TREE_SEARCH` with `min_transid = last_seen_transid` returns only items changed since
  then (this is what `btrfs subvolume find-new` does). It works as a persistent,
  never-wrapping change cursor.
- Deletions do not show up as items. They appear as changed parent-directory items,
  so re-read the `DIR_INDEX` entries of any directory whose inode transid advanced.
- Optional exact diff: `BTRFS_IOC_SEND` between a retained read-only snapshot and the
  current state gives a full rename/unlink/link stream.

**Live feed:** fanotify, the same as ext4.

### 3.3 ZFS (your `/SsdArray` and `/PlatterArray`)

**Bulk load**
- There is no stable public ioctl for bulk-enumerating ZPL objects. Use a **highly
  parallel `getdents64` + `statx(AT_STATX_DONT_SYNC)` walk**. ZFS metadata is usually hot
  in the ARC, so this is fast.
- Use work-stealing threads with one directory per task, `O_NOATIME`, and
  `openat2(RESOLVE_NO_XDEV)` per dataset.
- Optional research path: ZPL znodes store a **parent object number** in their system
  attributes (`ZPL_PARENT`), and `ZFS_IOC_OBJ_TO_PATH` resolves an object number to a
  path. A `zdb`-style object-set walk could give an MFT-style bulk read, but the format is
  unstable, so it stays a stretch goal.

**Resume: snapshot diff, effectively a USN journal**
- At each checkpoint, create a hidden snapshot such as `dataset@.everything-<txg>`. On
  startup, run `ZFS_IOC_DIFF` (what `zfs diff` uses) from that snapshot to the live
  dataset.
- The diff yields `+` (created), `-` (removed), `R` (renamed, old → new) and `M`
  (modified) per object. Apply it as an incremental replay.
- Roll the snapshot forward afterwards and destroy the old one.
- Grant the permissions with `zfs allow <user> snapshot,destroy,diff,mount <dataset>` if
  the daemon does not run as root.
- Cost: one lightweight snapshot per dataset. Until it is rolled forward, it pins the
  blocks of files deleted since the checkpoint, so keep the checkpoint interval short
  and document this.

**Live feed:** fanotify `FAN_MARK_FILESYSTEM` if OpenZFS supports file-handle reporting on
your version (its export ops support NFS, so it probably does; **verify in Phase 0**).
Fallback: recursive inotify, with `fs.inotify.max_user_watches` raised.

### 3.4 XFS

- **Bulk load:** `XFS_IOC_BULKSTAT` (v5) for inode attributes in large batches. Names come
  either from **parent pointers** (`XFS_IOC_GETPARENTS`, on recent kernels with
  `mkfs.xfs -n parent=1`), which give an MFT-like `ino → (parent, name)`, or from a
  parallel `getdents` walk.
- **Resume:** a bulkstat ctime sweep, the same algorithm as ext4 Pass 1.
- **Live feed:** fanotify.

### 3.5 Everything else

| Filesystem | Strategy |
|---|---|
| f2fs, bcachefs (out-of-tree), others | Generic: parallel `getdents` walk + fanotify (or inotify) + ctime-sweep resume |
| NFS, SMB, FUSE | Like Everything's "folder indexing": scheduled rescans, opt-in, off by default |
| tmpfs, proc, sysfs, cgroup, overlay | Excluded by default; overlay handled through its upper and lower layers if enabled |
| fscrypt-encrypted dirs, LUKS | LUKS is transparent because we read the `dm-*` device. fscrypt names on disk are ciphertext, so use the `getdents` path for those directories when unlocked |

### 3.6 Mount discovery

- Use `listmount(2)` and `statmount(2)` (6.8+) for a race-free mount table, with
  `/proc/self/mountinfo` as the fallback.
- Use fanotify **`FAN_MNT_ATTACH`/`FAN_MNT_DETACH`** (6.15+) to watch mounts as they come
  and go, the equivalent of Everything noticing volume arrival. Fallback: `poll()` on
  `/proc/self/mountinfo`.
- Identify volumes by filesystem UUID (`FS_IOC_GETFSUUID`, the superblock, or the ZFS GUID),
  not by mount path. Deduplicate bind mounts by `(dev, mount root)`.

---

## 4. Index design

### 4.1 In-memory layout (Everything-style)

```
names:   [u8]                       // one arena, NUL-separated, NFC-normalised UTF-8 (raw bytes kept for non-UTF-8 names)
folded:  [u8]                       // parallel case-folded copy for case-insensitive scans
entries: [Entry; N]                 // struct-of-arrays in practice
  Entry { parent: u32, name_off: u32, name_len: u16, flags: u16,
          size: u64, mtime: i64, ctime: i64, ino: u64, vol: u16 }
dir_children: CSR offsets           // children per directory, for path:/parent: queries and subtree ops
by_ino:  per-volume HashMap<ino, u32>   // fanotify/backends speak in inodes
sort_perm[key]: [u32; N]            // name, path, size, mtime, ext: maintained incrementally
```

- Target: **≤ 60 bytes/file** with size and dates, about 60 MB per 1M files. The optional
  fields are columnar and can be dropped.
- Hardlinks: one entry per *name*, with a shared inode attribute record.
- Updates go into a small delta segment that is merged into the main arrays in the
  background. Searches read the main arrays and the delta together (an LSM-lite design),
  so a burst of changes never blocks a search.

### 4.2 Search engine

- **Default path:** a multi-threaded linear scan over `folded`, using SIMD substring
  search (two-way or `memchr`-style first/last-byte filtering, with AVX2 or AVX-512 when
  available). Threads take chunks of the arena.
- Map arena offsets back to entries with a monotonically increasing `name_off`, then a
  binary search or a per-chunk start index.
- **Path terms** (`foo/bar`, `path:`) match per component against the parent chain, with
  a memoised "dir matches" bitset so each directory is evaluated once.
- **Incremental typing:** if the new query refines the previous one (an appended
  character), scan only the previous result set.
- **Optional trigram accelerator** (plocate-style posting lists) once the index passes
  about 20M names, to prefilter candidates before the exact scan.
- **Regex:** Rust's `regex` crate (a DFA, with no catastrophic backtracking), plus literal
  extraction to prefilter.
- **Cancellation:** every keystroke cancels the in-flight scan through a generation
  counter. The first page of results streams out before the full count is known.

### 4.3 Persistence

- Store the database as an **mmap-able file** per host, e.g.
  `/var/lib/everything-linux/index.db`, holding the arenas plus a per-volume **cursor
  record**:
  - ext4: UUID, jbd2 sequence, superblock counters, `max_ctime`
  - btrfs: fsid, per-subvolume `last_transid`
  - ZFS: dataset GUID, checkpoint snapshot name, txg
  - XFS or generic: UUID, `max_ctime`
- Checkpoint every N minutes and on shutdown. Write a new file and `rename()` it over the
  old one. CRC-check the header on load.
- Cold start with an up-to-date database: mmap it and serve queries in under 100 ms, then
  reconcile in the background.

---

## 5. Architecture

```
            ┌───────────────────────── evd (daemon) ─────────────────────────┐
 mounts ──▶ │ MountWatcher ─▶ VolumeManager                                  │
            │                   ├─ Ext4Backend  (raw io_uring + jbd2 overlay)│
            │                   ├─ BtrfsBackend (TREE_SEARCH_V2 + transid)   │
            │                   ├─ ZfsBackend   (walk + ZFS_IOC_DIFF)        │
            │                   ├─ XfsBackend   (BULKSTAT + parent ptrs)     │
            │                   └─ GenericBackend (getdents + inotify)       │
            │ FanotifyHub (one fd per sb) ─▶ EventCoalescer ─▶ IndexWriter   │
            │ Index (arenas, sort perms, delta segment) ◀── QueryEngine      │
            │ ACL filter (per-client uid/gids)                               │
            │ IPC: Unix socket (SO_PEERCRED) · D-Bus · optional HTTP         │
            └────────────────────────────────────────────────────────────────┘
                 ▲            ▲                 ▲                 ▲
              `ev` CLI    GTK4/Qt GUI    GNOME/KRunner search   fzf/rofi/scripts
```

### 5.1 Privileges and security (more important than on Windows)

- The daemon needs `CAP_SYS_ADMIN` (fanotify filesystem marks, btrfs tree search),
  `CAP_DAC_READ_SEARCH` (`open_by_handle_at`, reading every directory) and read access to
  block devices (`disk` group or `CAP_DAC_OVERRIDE`).
- Ship it as a **systemd service** with only those capabilities, `ProtectSystem=strict`,
  `PrivateNetwork=yes` unless HTTP is enabled, and seccomp filtering.
- **A multi-user leak to avoid:** Everything shows every indexed file to anyone who can
  reach the service. On Linux, the daemon **filters results by the requesting client's
  credentials** (`SO_PEERCRED` uid, plus gids from `/proc/<pid>/status`).
  - The index keeps mode, uid, gid and a "has ACL" bit for every directory.
  - A result is visible only if the client could traverse every ancestor (`x` bit) and
    read the parent directory listing (`r`).
  - Visibility is memoised per directory per query. POSIX ACLs are evaluated lazily for
    flagged directories.
  - Root clients, or a configured admin group, skip the check.
- Raw parsers are an attack surface. Fuzz the ext4 and jbd2 parsers (`cargo fuzz` with
  corrupted images), and never trust on-disk lengths.

### 5.2 IPC and clients

- **Protocol:** length-prefixed messages (Cap'n Proto or a small custom binary format)
  over `/run/everything-linux.sock`. Requests carry query, sort, offset/limit and columns.
  Results stream in pages, and the server pushes "results changed" for live-updating views.
- **`ev` CLI:** `es.exe`-compatible flags where sensible (`-n`, `-s`, `-sort`, `-csv`,
  `-0` for xargs), and `ev --fzf` mode.
- **GUI (`ev-gui`, gtk4-rs):** an Everything-style single window. A search box sits on
  top of a virtualised `GtkColumnView` that requests only the visible rows from the
  daemon. Columns are Name, Path, Size and Date Modified, and clicking a header sorts
  instantly using the sort permutations. Below is a status bar showing "N objects".
  Actions: Enter to open, Ctrl+Enter to open the containing folder (through the
  `org.freedesktop.FileManager1` D-Bus `ShowItems`, which selects the file), drag-and-drop
  out to other apps, copy path or name, and a right-click menu (Open with…, Copy, Move to
  Trash through `gio`, Properties). Also bookmarks and search history. Multiple windows
  share one daemon connection.
- **Tray icon and resident mode** (like Everything's "run in background"):
  - Use a **StatusNotifierItem** over D-Bus with the pure-Rust `ksni` crate, with no
    libappindicator dependency. It works natively on KDE, XFCE, Cinnamon, LXQt and
    waybar/sway. GNOME needs the AppIndicator extension (enabled by default on
    Ubuntu/Fedora). Detect a missing watcher (`org.kde.StatusNotifierWatcher`) and fall
    back to keeping a window open.
  - Left click toggles the search window. Middle click opens a new window. The menu holds
    *New Search Window*, *Bookmarks ▸*, *Index status* (per-volume: scanning, live,
    resuming, with counts), *Rescan volume ▸*, *Pause indexing*, *Options…* and *Exit*.
  - The icon state shows idle, indexing (with progress in the tooltip) or error, e.g.
    fanotify overflow or a raw-read failure that fell back to the walk.
  - Closing the window hides it to the tray instead of quitting, which makes reopening
    instant.
- **Global hotkey** (Everything's "show window" hotkey):
  - **Wayland:** the xdg-desktop-portal **GlobalShortcuts** portal through the `ashpd`
    crate (KDE Plasma, GNOME 48+, Hyprland). The user confirms the binding once in the
    desktop's own dialog.
  - **X11:** `XGrabKey` through `x11rb`.
  - Fallback: document binding `ev-gui --toggle` in the desktop's custom-shortcut
    settings. This sends a toggle over the session D-Bus to the running instance, so it
    stays single-instance.
- **Autostart:** an XDG autostart `.desktop` file, or the portal **Background** request
  (`ashpd`) for Flatpak. The tray app starts hidden with `--startup`.
- **Options dialog:** volumes to include or exclude (per mount, with raw vs walk mode per
  ext4 volume), exclude patterns, hotkey, tray behaviour, columns, fonts and theme
  (follows libadwaita dark/light).
- **Desktop search:** a GNOME Shell search provider (D-Bus) and a KRunner plugin.
- **HTTP server**, opt-in and bound to localhost by default, for parity with Everything's
  web UI.

---

## 6. Query language (Everything-compatible subset first)

| Area | Supported syntax |
|---|---|
| Phase 1 | Substring, `*`/`?` wildcards, space = AND, `|` OR, `!` NOT, `"quoted phrases"`, `< >` grouping, `case:`, `path:`, `regex:`, `file:`/`folder:`, `ext:a;b`, `size:` (with `>` `<` `..` and units), `dm:`/`dc:` (with `today`, `lastweek`, ranges) |
| Phase 2 | `parent:`, `child:`, `depth:`, `empty:`, `dupe:` (name, or size+name), `len:`, `startwith:`/`endwith:`, bookmarks, macros (`audio:`, `video:`, `doc:`, `exe:` → mode bits), user-defined filters |
| Phase 3 (slow path) | `content:` (reads files on demand, only within the result set), `attrib:`/`perm:`, `owner:`, `xattr:` |

Queries go through a parser into an AST, then a planner that puts cheap, selective
predicates first (name scan before stat fields before content). Name scans run on
`folded` by default.

---

## 7. Implementation phases

| Phase | Deliverable | Exit criteria |
|---|---|---|
**ext4 first.** v1 is "Everything for ext4". Other filesystems are v2.

| Phase | Deliverable | Exit criteria |
|---|---|---|
| **0 – ext4 spikes (1 wk)** | Throwaway tools: (a) ext4 raw inode-table + directory-block dumper, compared against `debugfs` and `find`, including the page-cache coherence test; (b) fanotify `FAN_MARK_FILESYSTEM` + `DFID_NAME` + `FAN_RENAME` logger on `/` | Files/sec of the raw read vs `find / -xdev`; coherence confirmed; the fanotify event stream understood (rename, cross-dir move, hardlink, `rm -rf` storms) |
| **1 – ext4 raw reader crate** | Pure-Rust read-only ext4 parser: superblock, group descriptors, inode tables, extents (+ legacy block maps), linear/htree/inline dirs, crc32c verification; io_uring batched reads; Pass 1/Pass 2 pipeline | Oracle-equal to `find -printf '%i %P\n'` on generated images covering every feature in the §3.1 table; fuzzed for 24 h without a panic |
| **2 – Core index + ext4 daemon** | Arena index, SIMD scan, fanotify live feed (handle → inode → entry), event coalescer, Unix socket, `ev` CLI, Phase 1 query syntax | `/` indexed in seconds; query < 20 ms p99; zero drift after a 1 h churn soak |
| **3 – Persistence & ext4 resume** | mmap database, checkpoints, superblock fast path, ctime-sweep resume, mount watcher (for ext4 volumes coming and going) | Restart with no changes → queryable < 200 ms; offline churn reconciled reading only the inode tables + changed dirs |
| **4 – Security hardening** | Per-uid ACL filtering, systemd unit, capability drop, raw parser in a separate seccomp'd worker | Unprivileged user cannot see entries under `0700` dirs of others |
| **5 – Clients** | `ev-gui` (GTK4 window + `ksni` tray icon + global hotkey + hide-to-tray + autostart + options dialog), GNOME search provider, KRunner, Phase 2 query syntax, sort permutations | Hotkey → window with focus in < 100 ms; usable as a daily driver on ext4 machines → **v1 release** |
| **6 – Generic backend** | Parallel `getdents` walker + inotify/fanotify + ctime-sweep resume for non-ext4 mounts (covers ZFS/XFS/btrfs basically) | All local mounts searchable, raw-speed on ext4 only |
| **7 – Native v2 backends** | ZFS snapshot-diff resume, btrfs `TREE_SEARCH_V2` + transid, XFS `BULKSTAT` + parent pointers | Oracle-equivalent; faster resume than the generic path |
| **8 – Extras** | Folder sizes (aggregated up the parent chain), `dupe:`, `content:`, HTTP UI, trigram accelerator, EFU-style export/import | Feature parity with Everything 1.4 |

### Test strategy

- **Oracle tests:** for each filesystem, build loop-device images (`mkfs` + scripted churn,
  including hardlinks, renames across directories, unicode and invalid-UTF-8 names, deep
  trees, directories with 1M entries), then diff the index dump against
  `find -printf '%i %P\n'`.
- **Live-consistency soak:** a churn generator (create, rename, delete, mv-across-dirs
  storms) runs while the daemon follows. Periodically freeze, compare with the oracle, and
  require zero drift.
- **Resume tests:** stop the daemon, churn, start it again, and require the index to match
  the oracle without a full rescan. Assert this through metrics (directories read, bytes
  read).
- **Kernel matrix:** CI with virtme-ng or QEMU on the oldest supported kernel (target
  5.17 for `FAN_RENAME`, with degraded fallback below that) up to the latest.

---

## 8. Risks and open questions

| Risk | Mitigation |
|---|---|
| Raw ext4 read races with live writes, giving torn or stale metadata | jbd2 overlay + fanotify started before the scan + per-directory `getdents` repair on any parse inconsistency; raw path can be disabled per volume |
| fanotify event queue overflow (`FAN_Q_OVERFLOW`) during huge churn | Large `FAN_UNLIMITED_QUEUE`; on overflow, run a ctime sweep from the last good point (cheap thanks to Pass 1 speed) |
| fanotify unsupported or limited on ZFS | Recursive inotify fallback with raised watch limits; snapshot-diff on a timer as a backstop |
| Retained ZFS snapshot pins deleted data | Short checkpoint interval, roll forward aggressively, make it opt-in with clear docs |
| Requires root-equivalent caps | Tight systemd sandbox, parsers in a separate seccomp'd worker process, fuzzing |
| Multi-user info leak | Per-client ACL filtering (§5.1), enforced in the daemon, not the client |
| Non-UTF-8 filenames | Store raw bytes; display lossy; match on bytes plus a folded UTF-8 view |
| Kernel-version spread (`FAN_RENAME` 5.17, `listmount` 6.8, `FAN_MNT_*` 6.15, XFS parent pointers ~6.1x) | Feature probing at startup, with a fallback for each; **verify exact versions in Phase 0** |

---

## 9. Stack

- **Language: Rust** (decided). Memory safety matters for raw on-disk parsers running privileged,
  and it has good SIMD (`memchr`, `std::simd`), `regex`, `io-uring` and `nix`/`rustix`
  for fanotify and ioctls.
- **Crates:** `rustix` (syscalls, fanotify, statx, `open_by_handle_at`), `io-uring`,
  `memchr`, `regex`, `memmap2`, `crossbeam`/`rayon`, `zbus` (D-Bus), `crc32c`.
- **GUI crates:** `gtk4` + `libadwaita` (window), `ksni` (tray, StatusNotifierItem),
  `ashpd` (GlobalShortcuts + Background portals), `x11rb` (X11 hotkey fallback). The GUI
  is a separate unprivileged binary that talks to the daemon over the socket.
- **ZFS:** call `ZFS_IOC_DIFF` through raw ioctl on `/dev/zfs` with nvlist encoding, or
  shell out to `zfs diff -FH` in Phase 4 as the first version, then replace it.
- **Workspace layout:** `crates/{ext4, index, query, fanotify, ipc, daemon, cli, gui}` for v1; `backend-{generic,zfs,btrfs,xfs}` added in v2.

---

## 10. Immediate next steps

1. Phase 0 spike (a): an ext4 raw reader on `/dev/nvme1n1` (read-only, buffered). Dump
   `(ino, parent, name)` and diff it against `find / -xdev -printf '%i %P\n'`. Time it
   against `find`. Run the page-cache coherence test (create a file, then read raw before
   `sync`).
2. Phase 0 spike (b): a fanotify `FAN_MARK_FILESYSTEM` logger on `/`. Record the event
   shapes for create, rename, cross-dir move, hardlink, and `rm -rf` of a large tree.
3. Build the ext4 test-image generator (`mkfs.ext4 -O <features>` on loop files + scripted
   churn), so the Phase 1 oracle tests exist before the parser does.
4. Scaffold the Rust workspace (`crates/ext4`, `index`, `query`, `fanotify`, `daemon`,
   `cli`), with a scan benchmark on a 10M-name synthetic corpus.
