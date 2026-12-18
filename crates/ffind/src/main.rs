//! ffind: instant file-name search for Linux.
//!
//! ext2/3/4 filesystems are indexed from raw metadata and kept current through a cursor
//! on the jbd2 journal. Everything else is walked in parallel, like `find`.

use ffind::glob::Pattern;
use ffind::index::{self, Base, DbFiles, Kid, Report, Scope, Snapshot, View};
use ffind::mounts::{self, Class, Mount};
use ffind::nudge::Nudge;
use ffind::out::{self, ft, Cmp, OutOpts, Sink};
use ffind::walk;
use ffind::bindex::{self, BtrfsSrc};
use ffind::zindex::{Stop, ZfsSrc};

mod daemon;
use std::collections::{HashMap, HashSet};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};


/// `println!` that doesn't panic when stdout is a closed pipe (`ffind ... | head`).
macro_rules! outln {
    ($($t:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}

const HELP: &str = r#"ffind - instant file-name search (ext4, ZFS and btrfs indexes that follow the journal)

USAGE
  ffind [OPTIONS] <NAME>            search every indexed filesystem
  ffind [OPTIONS] <PATH>            list PATH's entries (-r: everything below)
  ffind [OPTIONS] <PATH> <NAME>     search in PATH (-r: and below)

NAME
  name          the whole file name, as with          Makefile    -> Makefile only
                find -name                            readme -a   -> README, ReadMe, ...
  glob          * ? [a-z] [!x] over the whole name    '*.rs'  'IMG_????.jpg'
                                                      '*bobo*' for "contains bobo"
  path glob     contains '/': matched against the full path, on component boundaries;
                * and ? stay inside one component, ** spans any depth
                'src/*.rs'   'include/**/stdio.h'   '/etc/*/*.conf'
  Quote globs so the shell doesn't expand them.

OPTIONS
  -r, --recursive      with PATH: descend into subdirectories (global search always does)
  -a, --ignore-case    case-insensitive (ASCII fast path, Unicode-aware for non-ASCII)
  -t, --type LIST      only these types: file, dir, link (or find's letters f d l b c p s;
                       several: -t file,link). Default: every type
  -l, --long           type, size, mtime, path (stats each result)
      --size SPEC      +N bigger than, -N smaller than, N exactly; units k M G T (1024)
      --mtime SPEC     -N modified within, +N older than; units s m h d w (default d)
  -n, --limit N        stop after N results
  -s, --sort           sort output by path (otherwise streamed as found)
  -c, --count          print only the number of matches
  -0, --null           NUL-terminate results (for xargs -0)
  -I, --indexed-only   global search skips filesystems without an index (xfs, vfat,
                       /tmp, ...) instead of walking them
      --no-index       never use the raw index (pure parallel walk)
      --rebuild        discard saved indexes and rebuild
      --status         show index and cursor state for each ext4, ZFS and btrfs filesystem
      --stats          timing breakdown on stderr
      --no-sync        don't force a journal/txg commit first (results may lag ~5 s)
      --sync-wait MS   how long to wait for that commit (default 100)
      --watch SECS     daemon mode: keep every index current, polling the journals
      --follow         print changes as each poll finds them (root only):
                       "+ path" created, "- path" deleted, "> old -> new" renamed.
                       It compares the index before and after each poll, so a file
                       created and deleted between two polls never appears.
                       PATH, NAME and -t filter it; --watch SECS sets the interval (1)
  -j, --threads N      worker threads (default: CPUs, max 32)
  -q, --quiet          no notes on stderr
      --image IMG[:MOUNTPOINT]   (testing) search an ext4 image as if mounted there

EXAMPLES
  ffind nginx.conf                         where is it, on any disk
  ffind -a '*.pdf' -n 20                   first 20 PDFs, any case
  ffind ~/src '*.rs' -r -c                 how many Rust files under ~/src
  ffind / -r -t d node_modules             every node_modules dir
  ffind 'include/**/openssl/*.h'           headers in any include tree
  ffind '/etc/**/*.conf' -l                every config file under /etc
  ffind --size +1G -l '*'                  every file over 1 GiB, with sizes
  ffind --mtime -15m -t f '*'              files changed in the last 15 minutes
  ffind -0 -t f '*.orig' | xargs -0 rm     delete leftover .orig files
  ffind . -r '*.log' --mtime +30d          old logs below the current dir
  ffind /etc                               list /etc (instant, from the index)
  ffind -I -a 'invoice*2025'               only the instant indexes, no walking
  vim "$(ffind -n1 Cargo.toml)"            open the first match
  ffind -s -t f '*.desktop' | fzf          pick one interactively

HOW IT WORKS (no daemon)
  ext2/3/4: the first run reads inode tables + directory blocks straight from the block
  device (needs root, or: sudo setcap cap_dac_read_search+ep "$(command -v ffind)")
  into an on-disk database: an mmap'ed base searched in place, plus an append-only log.
  Every run nudges ext4 to commit its journal (syncfs in a detached helper, bounded
  wait), follows the jbd2 journal from the saved cursor, re-reads only directories whose
  inodes were logged, and appends that change to the log. If the journal lapped the
  cursor, or after an fsck, it re-checks every directory inode instead.
  ZFS (as root): reads the pool's disks directly (stripes, mirrors, RAID-Z, degraded
  too). The cursor is a transaction group: every block pointer records the txg it was
  born in, so a catch-up walks the dataset's object table and skips everything not
  newer than the saved txg. `zpool sync` is the commit nudge.
  btrfs (as root): reads each mounted subvolume through the kernel's tree-search ioctl.
  The cursor is a transaction id: the search skips every tree node older than it.
  Nested subvolumes and snapshots are walked. The nudge commits metadata only.
  --watch SECS runs the same catch-up in a loop, as a daemon (see USAGE.md).
  Other filesystems, or no permission: a parallel getdents walk, like find.
  Non-root users only see entries in directories they can read.
"#;

struct Cfg {
    path: Option<PathBuf>,
    pattern: Option<String>,
    recursive: bool,
    icase: bool,
    exact: bool,
    all_fs: bool,
    no_index: bool,
    rebuild: bool,
    status: bool,
    stats: bool,
    quiet: bool,
    threads: usize,
    image: Option<(PathBuf, PathBuf)>,
    /// How long to wait for the commit nudge (None = don't nudge).
    sync_wait: Option<Duration>,
    /// `--sync-wait` was given (`--follow` only nudges when asked to).
    sync_asked: bool,
    /// Daemon mode: follow every indexed filesystem at this interval.
    watch: Option<Duration>,
    /// Print changes as they happen.
    follow: bool,
    out: OutOpts,
}

fn parse_num_unit(s: &str, units: &[(char, i64)], default: i64) -> Option<i64> {
    let s = s.trim();
    let (num, mult) = match s.chars().last() {
        Some(c) if c.is_ascii_alphabetic() => {
            let m = units.iter().find(|(u, _)| *u == c || u.eq_ignore_ascii_case(&c))?.1;
            (&s[..s.len() - 1], m)
        }
        _ => (s, default),
    };
    let v: f64 = num.parse().ok()?;
    Some((v * mult as f64) as i64)
}

fn parse_cmp(spec: &str, units: &[(char, i64)], default: i64) -> Option<Cmp> {
    let (sign, rest) = match spec.chars().next()? {
        '+' => ('+', &spec[1..]),
        '-' => ('-', &spec[1..]),
        _ => ('=', spec),
    };
    let v = parse_num_unit(rest, units, default)?;
    Some(match sign {
        '+' => Cmp::Gt(v),
        '-' => Cmp::Lt(v),
        _ => Cmp::Eq(v),
    })
}

fn parse_args(mut args: Vec<String>) -> Result<Cfg, String> {
    let mut cfg = Cfg {
        path: None,
        pattern: None,
        recursive: false,
        icase: false,
        // Like `find -name`: a plain NAME is the whole file name.
        exact: true,
        all_fs: true,
        no_index: false,
        rebuild: false,
        status: false,
        stats: false,
        quiet: false,
        threads: ext4::par::default_threads(),
        image: None,
        sync_wait: Some(Duration::from_millis(100)),
        sync_asked: false,
        watch: None,
        follow: false,
        out: OutOpts { term: b'\n', ..Default::default() },
    };
    let mut pos: Vec<String> = Vec::new();
    args.reverse();
    let size_units = [('c', 1), ('k', 1 << 10), ('M', 1 << 20), ('G', 1 << 30), ('T', 1 << 40)];
    let time_units = [('s', 1), ('m', 60), ('h', 3600), ('d', 86400), ('w', 604800)];
    let mut no_more_flags = false;
    while let Some(a) = args.pop() {
        if no_more_flags || !a.starts_with('-') || a == "-" {
            pos.push(a);
            continue;
        }
        let val = |name: &str, args: &mut Vec<String>| args.pop().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--" => no_more_flags = true,
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            "--version" => {
                outln!("ffind {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--recursive" => cfg.recursive = true,
            "--ignore-case" => cfg.icase = true,
            "--exact" => cfg.exact = true,
            "--long" => cfg.out.long = true,
            "--null" => cfg.out.term = 0,
            "--sort" => cfg.out.sort = true,
            "--count" => cfg.out.count_only = true,
            "--all-fs" => cfg.all_fs = true,
            "--indexed-only" => cfg.all_fs = false,
            "--no-index" => cfg.no_index = true,
            "--rebuild" => cfg.rebuild = true,
            "--status" => cfg.status = true,
            "--stats" => cfg.stats = true,
            "--quiet" => cfg.quiet = true,
            "--no-sync" => cfg.sync_wait = None,
            "--follow" => cfg.follow = true,
            "--watch" => {
                let secs: f64 = val(&a, &mut args)?.parse().map_err(|_| "bad --watch (seconds)".to_string())?;
                if !(0.05..=86400.0).contains(&secs) {
                    return Err("--watch takes seconds between 0.05 and 86400".into());
                }
                cfg.watch = Some(Duration::from_secs_f64(secs));
            }
            "--sync-wait" => {
                let ms: u64 = val(&a, &mut args)?.parse().map_err(|_| "bad --sync-wait".to_string())?;
                cfg.sync_wait = (ms > 0).then(|| Duration::from_millis(ms));
                cfg.sync_asked = true;
            }
            "-t" | "--type" => {
                for word in val(&a, &mut args)?.split(',').map(str::trim) {
                    // Words, or find's letters (which can be run together: -t fd).
                    let letters = match word {
                        "file" | "files" => "f",
                        "dir" | "dirs" | "directory" | "directories" | "folder" | "folders" => "d",
                        "link" | "links" | "symlink" | "symlinks" => "l",
                        w => w,
                    };
                    for c in letters.chars() {
                        let t = ft::from_letter(c).ok_or(format!("unknown type '{word}' (use file, dir, link, or the letters f d l b c p s)"))?;
                        cfg.out.types |= 1 << t;
                    }
                }
            }
            "-n" | "--limit" => {
                cfg.out.limit = Some(val(&a, &mut args)?.parse().map_err(|_| "bad --limit".to_string())?)
            }
            "-j" | "--threads" => {
                cfg.threads = val(&a, &mut args)?.parse().map_err(|_| "bad --threads".to_string())?
            }
            "--size" => {
                let v = val(&a, &mut args)?;
                cfg.out.size = Some(parse_cmp(&v, &size_units, 1).ok_or(format!("bad --size '{v}'"))?);
            }
            "--mtime" => {
                let v = val(&a, &mut args)?;
                cfg.out.age = Some(parse_cmp(&v, &time_units, 86400).ok_or(format!("bad --mtime '{v}'"))?);
            }
            "--image" => {
                let v = val(&a, &mut args)?;
                let (img, mp) = match v.rsplit_once(':') {
                    Some((i, m)) if m.starts_with('/') => (i.to_string(), m.to_string()),
                    _ => (v.clone(), "/".to_string()),
                };
                cfg.image = Some((PathBuf::from(img), PathBuf::from(mp)));
            }
            s if s.starts_with("--") => return Err(format!("unknown option {s}")),
            s => {
                // Bundled short flags: -ra, -rat f (a value flag must come last).
                let flags: Vec<char> = s[1..].chars().collect();
                for (i, c) in flags.iter().enumerate() {
                    let last = i + 1 == flags.len();
                    match c {
                        'r' => cfg.recursive = true,
                        'a' | 'i' => cfg.icase = true,
                        'x' => cfg.exact = true,
                        'l' => cfg.out.long = true,
                        '0' => cfg.out.term = 0,
                        's' => cfg.out.sort = true,
                        'c' => cfg.out.count_only = true,
                        'A' => cfg.all_fs = true,
                        'I' => cfg.all_fs = false,
                        'q' => cfg.quiet = true,
                        't' | 'n' | 'j' if last => args.push(format!("-{c}")),
                        't' | 'n' | 'j' => {
                            args.push(flags[i + 1..].iter().collect());
                            args.push(format!("-{c}"));
                            break;
                        }
                        _ => return Err(format!("unknown option -{c}")),
                    }
                }
            }
        }
    }
    cfg.out.now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let looks_like_path =
        |a: &str| a.starts_with('/') || a.starts_with("./") || a.starts_with("../") || a == "." || a == "..";
    match pos.len() {
        0 if cfg.status || cfg.watch.is_some() || cfg.follow => {}
        0 if cfg.out.size.is_some() || cfg.out.age.is_some() || cfg.out.types != 0 => {}
        0 => return Err("nothing to search for (see --help)".into()),
        1 => {
            let a = &pos[0];
            let is_dir = if cfg.image.is_some() { a.starts_with('/') && !a.contains('*') } else { Path::new(a).is_dir() };
            if looks_like_path(a) && is_dir {
                cfg.path = Some(PathBuf::from(a));
            } else {
                cfg.pattern = Some(a.clone());
            }
        }
        2 => {
            // PATH NAME; accept NAME PATH too when only the second is a directory.
            let (mut p, mut n) = (0, 1);
            if cfg.image.is_none() && !Path::new(&pos[0]).is_dir() && Path::new(&pos[1]).is_dir() {
                (p, n) = (1, 0);
            }
            cfg.path = Some(PathBuf::from(&pos[p]));
            cfg.pattern = Some(pos[n].clone());
        }
        _ => return Err("too many arguments (quote globs: '*.rs')".into()),
    }
    Ok(cfg)
}
// ---- databases ---------------------------------------------------------------------

/// The filesystem behind a database, kept open so the daemon can catch up again and again.
enum Source {
    Ext4(ext4::Fs),
    Zfs(Box<ZfsSrc>),
    Btrfs(BtrfsSrc),
    /// Not open right now. The daemon closes btrfs between polls: its handle is a
    /// directory on the mount, and holding that would keep the filesystem from being
    /// unmounted.
    Closed,
}

impl Source {
    /// When each of these inodes (index numbers) was created, in nanoseconds since the
    /// epoch. Inodes whose creation time can't be told are left out.
    fn created_at(&self, inos: &[u32]) -> HashMap<u32, i64> {
        match self {
            Source::Ext4(fs) => ext4::par::read_inodes(fs, inos, true)
                .map(|v| v.into_iter().filter_map(|(i, d)| Some((i, d?.inode.crtime_ns?))).collect())
                .unwrap_or_default(),
            Source::Zfs(s) => inos
                .iter()
                .filter_map(|&ino| {
                    // The root directory and number 2 trade places in the index.
                    let obj = if ino == index::ROOT_INO { s.ds.root } else if ino as u64 == s.ds.root { index::ROOT_INO as u64 } else { ino as u64 };
                    Some((ino, zfs::dsl::object_crtime(&s.pool, &s.ds.os, obj).ok()?? as i64))
                })
                .collect(),
            Source::Btrfs(_) | Source::Closed => HashMap::new(),
        }
    }

    /// btrfs never gives an inode number to a second file; ext4 and ZFS do.
    fn reuses_inodes(&self) -> bool {
        !matches!(self, Source::Btrfs(_) | Source::Closed)
    }

    /// ZFS: the root directory's object number (it trades places with 2 in the index).
    fn root_obj(&self) -> Option<u64> {
        match self {
            Source::Zfs(s) => Some(s.ds.root),
            _ => None,
        }
    }
}

struct Loaded {
    snap: Snapshot,
    files: DbFiles,
    report: Report,
    open: Duration,
    nudge: Option<Option<Duration>>,
    /// What to persist: a whole new base, or log records.
    persist: Persist,
    lock: Option<std::fs::File>,
    /// btrfs: the index directory mounted at the mount point (the index covers the whole
    /// subvolume, and mountinfo's root there is a path in the top-level volume).
    view_root: Option<u32>,
    src: Source,
    /// When the last catch-up of this database started (nanoseconds since the epoch).
    seen_at: i64,
    /// `--follow`: creation times of the files the last catch-up reported as new. They may
    /// be younger than `seen_at` (created while it waited for a commit), so their exact
    /// creation time is what identifies them in the next one.
    newborn: HashMap<u32, i64>,
    /// Counts the catch-ups that found changes.
    events_seen: u64,
}

fn now_ns() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0)
}

enum Persist {
    Nothing,
    Base,
    Append(Vec<Vec<u8>>),
}

/// What [`Dbs::persist`] did.
enum Saved {
    Nothing,
    /// Log records appended: bytes and count.
    Appended(u64, usize),
    /// The base file was replaced (and its log started afresh).
    Base,
}

/// Turns the entries a catch-up added and removed into events with full paths. A
/// removal and an addition of the same, older inode are reported as one rename.
fn events_of(m: &Mount, l: &mut Loaded, added: Vec<index::EntryChange>, removed: Vec<(index::EntryChange, Option<Vec<u8>>)>, since: i64) -> Vec<Event> {
    // A mount of a subdirectory shows other paths than the index's: leave it out.
    if m.is_partial() {
        return Vec::new();
    }
    let full = |dir: &[u8], name: &[u8]| -> Vec<u8> {
        let mut p = m.point.as_os_str().as_bytes().to_vec();
        for part in [dir, name] {
            if !part.is_empty() {
                if p.last() != Some(&b'/') {
                    p.push(b'/');
                }
                p.extend_from_slice(part);
            }
        }
        p
    };
    let mut gone: Vec<Option<(index::EntryChange, Vec<u8>)>> = removed.into_iter().filter_map(|(c, dir)| dir.map(|d| Some((full(&d, &c.name), c))).map(|x| x.map(|(p, c)| (c, p)))).collect();
    let mut by_ino: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, g) in gone.iter().enumerate() {
        if let Some((c, _)) = g {
            by_ino.entry(c.ino).or_default().push(i);
        }
    }
    // Creation times of the new entries' inodes. Capped: past this many at once, a rename
    // among them may be reported as a deletion and a creation.
    const MAX_AGES: usize = 4096;
    let inos: Vec<u32> = added.iter().map(|a| a.ino).filter(|&i| i > 2).take(MAX_AGES).collect();
    let created = l.src.created_at(&inos);
    let before = std::mem::replace(&mut l.newborn, created);
    l.events_seen += 1;
    let created = &l.newborn;
    // Was this inode already known at the last catch-up, as the same file?
    let same_file = |ino: u32| -> bool {
        ino > 2 && (!l.src.reuses_inodes() || created.get(&ino).is_some_and(|c| *c < since || before.get(&ino) == Some(c)))
    };
    let mut out = Vec::new();
    for a in added {
        let Some(dir) = l.snap.internal_path(a.dir) else { continue };
        let to = full(&dir, &a.name);
        // Same inode gone from one name and present under another: a rename, if the
        // inode is older than this window (its number wasn't just reused).
        let from = by_ino.get_mut(&a.ino).and_then(|list| {
            let k = list.iter().position(|&i| gone[i].as_ref().is_some_and(|(c, _)| c.ftype == a.ftype))?;
            if !same_file(a.ino) {
                return None;
            }
            gone[list.swap_remove(k)].take()
        });
        match from {
            Some((_, from)) => out.push(Event::Renamed { from, to, ftype: a.ftype }),
            None => out.push(Event::Created { path: to, ftype: a.ftype }),
        }
    }
    out.extend(gone.into_iter().flatten().map(|(c, path)| Event::Deleted { path, ftype: c.ftype }));
    out
}

/// Lists a directory through the mount (getdents), for directories the raw readers
/// can't decode. `ino` maps the kernel's inode numbers to the index's.
fn list_via_mount(m: &Mount, ino: impl Fn(u64) -> u32 + Sync) -> impl Fn(&[u8]) -> Option<Vec<Kid>> + Sync {
    let point = m.point.clone();
    let bind_root = m.is_partial();
    move |ip: &[u8]| -> Option<Vec<Kid>> {
        if bind_root {
            return None;
        }
        use std::os::unix::fs::DirEntryExt;
        let p = point.join(std::ffi::OsStr::from_bytes(ip));
        Some(
            std::fs::read_dir(p)
                .ok()?
                .flatten()
                .map(|e| Kid {
                    ino: ino(e.ino()),
                    ftype: e.file_type().map(ft::from_std).unwrap_or(ft::UNKNOWN),
                    // Read through the mount: no position is known, so such a
                    // directory is always re-read whole.
                    tag: index::TAG_UNKNOWN,
                    name: e.file_name().as_bytes().into(),
                })
                .collect(),
        )
    }
}

/// ZFS and btrfs are indexed only as root: ZFS reads the pool's devices, and the btrfs
/// tree-search ioctl needs CAP_SYS_ADMIN.
fn zfs_readable() -> bool {
    (unsafe { libc::geteuid() } == 0) || PRELOADED.load(std::sync::atomic::Ordering::Relaxed)
}

type Cell = Arc<OnceLock<Result<Arc<Loaded>, String>>>;

struct Dbs {
    cells: Mutex<HashMap<(u32, u32, String), Cell>>,
    cache_dir: PathBuf,
    threads: usize,
    rebuild: bool,
    live: bool,
    nudges: HashMap<(u32, u32), Nudge>,
    deadline: Instant,
    /// Never persist (daemon workers: the daemon's own loop does that).
    readonly: bool,
    /// `--follow`: collect the individual entry changes each catch-up applies.
    events: Option<Mutex<Vec<Event>>>,
}

/// One change to the namespace, decoded from a filesystem's journal.
enum Event {
    Created { path: Vec<u8>, ftype: u8 },
    Deleted { path: Vec<u8>, ftype: u8 },
    Renamed { from: Vec<u8>, to: Vec<u8>, ftype: u8 },
}

fn cache_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("FFIND_CACHE_DIR") {
        return PathBuf::from(d);
    }
    if unsafe { libc::geteuid() } == 0 {
        return PathBuf::from("/var/cache/ffind");
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("ffind")
}

fn cache_dir_for(cfg: &Cfg) -> PathBuf {
    match &cfg.image {
        Some((img, _)) => img.parent().unwrap_or(Path::new(".")).join(".ffind-test-cache"),
        None => cache_dir(),
    }
}

/// Compact when the log is large relative to the base, or the overlay is big.
fn wants_compaction(s: &Snapshot) -> bool {
    if std::env::var_os("FFIND_TEST_COMPACT").is_some() {
        return true;
    }
    let base = s.base.mapped_bytes() as u64;
    // Every log record is replayed by each run, so a long log is folded in as well.
    s.log_bytes > (base / 8).max(8 << 20) || s.overlay_dirs() > (s.base.dirs().len() / 16).max(4096) || s.log_records > 4096
}

impl Dbs {
    fn get(&self, m: &Mount) -> Result<Arc<Loaded>, String> {
        let key = m.fs_id();
        let cell = self.cells.lock().unwrap().entry(key).or_default().clone();
        cell.get_or_init(|| self.load(m).map(Arc::new)).clone()
    }

    fn lock(files: &DbFiles) -> Option<std::fs::File> {
        // One writer per database at a time; concurrent runs still search, but don't persist.
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&files.lock).ok().filter(|f| f.try_lock().is_ok())
    }

    /// Opens the filesystem behind a mount: the ext4 device, the ZFS pool's disks, or
    /// the btrfs subvolume. Returns it with its database name, id and (btrfs) view root.
    fn open_source(&self, m: &Mount) -> Result<(Source, String, [u8; 16], Option<u32>), String> {
        match mounts::class(&m.fstype) {
            Class::Zfs => {
                let s = ZfsSrc::open(&m.source, &self.cache_dir, self.rebuild)?;
                let (name, uuid) = (s.db_name(), s.uuid());
                Ok((Source::Zfs(Box::new(s)), name, uuid, None))
            }
            Class::Btrfs => {
                let s = BtrfsSrc::open(&m.point)?;
                let view_root = s.sv.opened_ino().ok().and_then(bindex::index_ino);
                let (name, uuid) = (s.db_name(), s.uuid());
                Ok((Source::Btrfs(s), name, uuid, view_root))
            }
            _ => {
                let dev = mounts::device_path(m);
                let fs = ext4::Fs::open(&dev).map_err(|e| format!("cannot read {}: {e}", dev.display()))?;
                let (name, uuid) = (fs.sb.uuid_string(), fs.sb.uuid);
                Ok((Source::Ext4(fs), name, uuid, None))
            }
        }
    }

    /// Lists a directory through the mount, in the index's inode numbering.
    fn fallback(m: &Mount, root_obj: Option<u64>) -> impl Fn(&[u8]) -> Option<Vec<Kid>> + Sync {
        list_via_mount(m, move |i| match root_obj {
            // ZFS: the root and number 2 trade places.
            Some(r) if i == r => index::ROOT_INO,
            Some(r) if i == index::ROOT_INO as u64 => r as u32,
            _ => i as u32,
        })
    }

    /// Full scan of the filesystem.
    fn build(&self, m: &Mount, src: &mut Source) -> Result<(Snapshot, Report), String> {
        let fb = Dbs::fallback(m, src.root_obj());
        match src {
            Source::Ext4(fs) => {
                // A full scan walks every group: use their current descriptors.
                fs.refresh().and_then(|_| fs.reload_groups()).map_err(|e| e.to_string())?;
                Snapshot::build(fs, self.threads, &fb).map_err(|e| e.to_string())
            }
            Source::Zfs(s) => Snapshot::build_zfs(s, self.threads, &fb),
            Source::Btrfs(s) => Snapshot::build_btrfs(s, self.threads),
            Source::Closed => Err("the filesystem is not open".into()),
        }
    }

    /// Brings a loaded database up to the filesystem's current state by following its
    /// cursor (the jbd2 journal, ZFS transaction groups, btrfs transaction ids), and
    /// queues the change for [`Self::persist`]. Rebuilds if the cursor can't be followed.
    fn catch_up(&self, m: &Mount, l: &mut Loaded) -> Result<(), String> {
        // Recorded as of the start: something created while this runs may or may not
        // be seen by it, so only what predates the start is known to be in the index.
        let started = now_ns();
        let generation = l.events_seen;
        let r = self.catch_up_inner(m, l);
        l.seen_at = started;
        if l.events_seen == generation {
            l.newborn.clear(); // nothing changed: whatever was new is older than `seen_at` now
        }
        r
    }

    fn catch_up_inner(&self, m: &Mount, l: &mut Loaded) -> Result<(), String> {
        // The filesystem must have committed everything up to "now": wait (briefly) for the nudge.
        l.nudge = self.nudges.get(&m.dev).map(|n| n.wait(self.deadline));
        if matches!(l.src, Source::Closed) {
            l.src = self.open_source(m)?.0;
        }
        let fb = Dbs::fallback(m, l.src.root_obj());
        let outcome: Result<(Report, Option<index::Delta>), String> = match &mut l.src {
            Source::Ext4(fs) => {
                // The superblock was read at open: take a fresh one. (Group descriptors
                // are re-read only where needed: big filesystems have 100,000+.)
                fs.refresh().map_err(|e| format!("cannot read {}: {e}", mounts::device_path(m).display()))?;
                l.snap.catch_up(fs, self.live, self.threads, &fb).map_err(|e| format!("catch-up failed: {e}"))
            }
            Source::Zfs(src) => {
                // Pick up the newest uberblock (the nudge forces one out).
                src.refresh()?;
                let mut out = Err("the pool kept changing under the catch-up".to_string());
                for attempt in 0..40 {
                    match l.snap.catch_up_zfs(src, self.threads, &fb) {
                        Ok(r) => {
                            out = Ok(r);
                            break;
                        }
                        Err(Stop::Rebuild(e)) => {
                            out = Err(e);
                            break;
                        }
                        // Blocks were rewritten under us: a newer uberblock is out or due.
                        Err(Stop::Stale) => {
                            if attempt > 0 {
                                std::thread::sleep(Duration::from_millis(50));
                            }
                            src.refresh()?;
                        }
                    }
                }
                out
            }
            Source::Btrfs(src) => l.snap.catch_up_btrfs(src, self.threads),
            Source::Closed => Err("the filesystem could not be opened".into()),
        };
        match outcome {
            Ok((report, delta)) => {
                l.report = report;
                if let Some(d) = delta {
                    // For `--follow`: what this change adds and removes, with the paths
                    // of removed entries resolved while the index still has them.
                    let before = self.events.as_ref().map(|_| {
                        let ch = l.snap.entry_changes(&d);
                        let removed: Vec<(index::EntryChange, Option<Vec<u8>>)> =
                            ch.removed.into_iter().map(|c| (l.snap.internal_path(c.dir), c)).map(|(p, c)| (c, p)).collect();
                        // An inode the index knew was there when we last looked. File
                        // timestamps come from a coarser clock than ours: allow for that.
                        (ch.added, removed, l.seen_at - 10_000_000)
                    });
                    if self.readonly {
                        // A query worker never writes: skip building the log record.
                        l.snap.apply(d);
                        if let (Some(sink), Some((added, removed, since))) = (&self.events, before) {
                            sink.lock().unwrap().extend(events_of(m, l, added, removed, since));
                        }
                        return Ok(());
                    }
                    let bytes = l.snap.encode_delta(&d);
                    l.snap.apply(d);
                    if let (Some(sink), Some((added, removed, since))) = (&self.events, before) {
                        sink.lock().unwrap().extend(events_of(m, l, added, removed, since));
                    }
                    l.persist = match std::mem::replace(&mut l.persist, Persist::Nothing) {
                        Persist::Nothing => Persist::Append(vec![bytes]),
                        Persist::Append(mut v) => {
                            v.push(bytes);
                            Persist::Append(v)
                        }
                        Persist::Base => Persist::Base,
                    };
                }
            }
            Err(why) => {
                let (snap, mut report) = self.build(m, &mut l.src)?;
                report.mode = format!("full build ({why})");
                l.snap = snap;
                l.report = report;
                l.persist = Persist::Base;
            }
        }
        Ok(())
    }

    /// Opens a filesystem and its database, and catches up (or builds the database).
    fn load(&self, m: &Mount) -> Result<Loaded, String> {
        let t = Instant::now();
        {
            use std::os::unix::fs::DirBuilderExt;
            let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.cache_dir);
        }
        let (mut src, name, uuid, view_root) = self.open_source(m)?;
        let files = DbFiles::new(&self.cache_dir, &name);
        let lock = if self.readonly { None } else { Dbs::lock(&files) };
        let snap = if self.rebuild { None } else { Snapshot::open(&files, &uuid) };
        let open = t.elapsed();
        match snap {
            Some(snap) => {
                let mut l = Loaded { snap, files, report: Report::default(), open, nudge: None, persist: Persist::Nothing, lock, view_root, src, seen_at: now_ns(), newborn: HashMap::new(), events_seen: 0 };
                self.catch_up(m, &mut l)?;
                Ok(l)
            }
            None => {
                let nudge = self.nudges.get(&m.dev).map(|n| n.wait(self.deadline));
                if let Source::Zfs(s) = &mut src {
                    s.refresh()?;
                }
                let (snap, mut report) = self.build(m, &mut src)?;
                report.mode = "full build (no database yet)".into();
                Ok(Loaded { snap, files, report, open, nudge, persist: Persist::Base, lock, view_root, src, seen_at: now_ns(), newborn: HashMap::new(), events_seen: 0 })
            }
        }
    }

    /// Writes what a database caught up on: appends to its log, or rewrites the base
    /// when there is no usable log or the log has grown too long.
    fn persist(&self, l: &Loaded, stats: bool) -> Saved {
        if l.lock.is_none() {
            return Saved::Nothing;
        }
        let t = Instant::now();
        let write_base = |a: &index::Arrays, what: &str| -> Saved {
            let gen = index::new_gen();
            let r = Base::write(&l.files.base, a, l.snap.base.uuid, gen, &l.snap.st).and_then(|_| index::new_log(&l.files.log, gen));
            if stats {
                eprintln!(
                    "[save] {what} {} ({} dirs, {} entries) in {:.1} ms{}",
                    l.files.base.display(),
                    a.dirs.len(),
                    a.ino.len(),
                    t.elapsed().as_secs_f64() * 1e3,
                    r.as_ref().err().map(|e| format!(" FAILED: {e}")).unwrap_or_default()
                );
            }
            if r.is_ok() {
                Saved::Base
            } else {
                Saved::Nothing
            }
        };
        match &l.persist {
            Persist::Nothing if std::env::var_os("FFIND_TEST_COMPACT").is_some() && l.snap.overlay_dirs() > 0 => {
                write_base(&l.snap.compact(), "compacted base")
            }
            Persist::Nothing => Saved::Nothing,
            Persist::Base => match l.snap.owned_arrays() {
                Some(a) => write_base(a, "new base"),
                None => write_base(&l.snap.compact(), "new base"),
            },
            Persist::Append(records) => {
                if wants_compaction(&l.snap) {
                    return write_base(&l.snap.compact(), "compacted base");
                }
                let mut bytes = 0u64;
                for r in records {
                    if index::append_log(&l.files.log, l.snap.base.gen, r).is_err() {
                        // Log missing or from another base: fold everything into a new base.
                        return write_base(&l.snap.compact(), "rewrote base");
                    }
                    bytes += r.len() as u64 + 8;
                }
                if stats {
                    eprintln!("[save] appended {bytes} B to {} in {:.2} ms", l.files.log.display(), t.elapsed().as_secs_f64() * 1e3);
                }
                Saved::Appended(bytes, records.len())
            }
        }
    }

    fn save_all(&self, stats: bool) {
        let cells: Vec<Cell> = self.cells.lock().unwrap().values().cloned().collect();
        for c in cells {
            if let Some(Ok(l)) = c.get() {
                self.persist(l, stats);
            }
        }
    }
}

// ---- sources -----------------------------------------------------------------------

enum IScope {
    All,
    Children(PathBuf),
    Subtree(PathBuf),
}

enum Src {
    Index { m: Mount, scope: IScope },
    Walk { root: PathBuf, rec: bool },
}

fn plan(cfg: &Cfg, mounts: &[Mount]) -> (Vec<Src>, Vec<String>) {
    let mut srcs = Vec::new();
    let mut skipped = Vec::new();
    let usable = |m: &Mount| {
        !cfg.no_index
            && match mounts::class(&m.fstype) {
                Class::Ext4 => cfg.image.is_some() || !mounts::user_controlled(m),
                Class::Btrfs => cfg.image.is_none() && zfs_readable() && !mounts::user_controlled(m),
                Class::Zfs => cfg.image.is_none() && zfs_readable(),
                _ => false,
            }
    };
    match &cfg.path {
        None => {
            let mut seen = HashSet::new();
            let mut ext: Vec<&Mount> = mounts.iter().filter(|m| usable(m)).collect();
            ext.sort_by_key(|m| (m.is_partial(), m.point.as_os_str().len()));
            for m in ext {
                if seen.insert(m.fs_id()) {
                    srcs.push(Src::Index { m: m.clone(), scope: IScope::All });
                }
            }
            for m in mounts {
                match mounts::class_of(m) {
                    Class::Local | Class::Ext4 | Class::Zfs | Class::Btrfs if cfg.no_index || (cfg.all_fs && !usable(m)) => {
                        srcs.push(Src::Walk { root: m.point.clone(), rec: true });
                    }
                    Class::Local | Class::Zfs | Class::Btrfs if !usable(m) => skipped.push(format!("{} ({})", m.point.display(), m.fstype)),
                    _ => {}
                }
            }
        }
        Some(p) => {
            let Some(m) = mounts::containing(mounts, p) else { return (srcs, skipped) };
            let scope = if cfg.recursive { IScope::Subtree(p.clone()) } else { IScope::Children(p.clone()) };
            srcs.push(if usable(m) {
                Src::Index { m: m.clone(), scope }
            } else {
                Src::Walk { root: p.clone(), rec: cfg.recursive }
            });
            if cfg.recursive {
                for n in mounts::below(mounts, p) {
                    match mounts::class_of(n) {
                        _ if usable(n) => srcs.push(Src::Index { m: n.clone(), scope: IScope::Subtree(n.point.clone()) }),
                        Class::Skip => {}
                        _ => srcs.push(Src::Walk { root: n.point.clone(), rec: true }),
                    }
                }
            }
        }
    }
    (srcs, skipped)
}

/// Directories of `m`'s filesystem that other mounts cover.
fn hidden_dirs(m: &Mount, mounts: &[Mount], resolve_in: &dyn Fn(&Path) -> Option<u32>) -> HashSet<u32> {
    let mut h = HashSet::new();
    for n in mounts::below(mounts, &m.point) {
        if let Ok(rel) = n.point.strip_prefix(&m.point) {
            // A directory bind-mounted onto itself (systemd's ProtectSystem does this to
            // /usr and /etc) still shows the same files: nothing is hidden.
            if n.fs_id() == m.fs_id() && n.root == m.root.join(rel) {
                continue;
            }
            if let Some(ino) = resolve_in(rel) {
                h.insert(ino);
            }
        }
    }
    h
}

struct Ctx<'a> {
    cfg: &'a Cfg,
    mounts: &'a [Mount],
    prune: HashSet<PathBuf>,
    pat: Pattern,
    sink: &'a Sink,
    dbs: &'a Dbs,
    notes: Mutex<Vec<String>>,
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn run(src: &Src, cx: &Ctx) {
    let t = Instant::now();
    match src {
        Src::Walk { root, rec } => {
            walk::walk(root.clone(), *rec, &cx.prune, &cx.pat, cx.sink, cx.cfg.threads);
            if cx.cfg.stats {
                eprintln!("[{}] walk in {:.1} ms", root.display(), ms(t.elapsed()));
            }
        }
        Src::Index { m, scope } => {
            let loaded = match cx.dbs.get(m) {
                Ok(l) => l,
                Err(e) => {
                    if cx.cfg.image.is_some() {
                        cx.notes.lock().unwrap().push(e);
                        return;
                    }
                    let (root, rec) = match scope {
                        IScope::All => (m.point.clone(), true),
                        IScope::Children(p) => (p.clone(), false),
                        IScope::Subtree(p) => (p.clone(), true),
                    };
                    // Through the daemon this only happens for a filesystem mounted since
                    // its last poll (it is indexed by the next one): no advice needed.
                    if !PRELOADED.load(std::sync::atomic::Ordering::Relaxed) {
                        cx.notes.lock().unwrap().push(format!(
                            "{e}\n  -> walked {} instead. For the instant index run as root, or:\n     sudo setcap cap_dac_read_search+ep \"$(command -v ffind)\"",
                            root.display()
                        ));
                    }
                    return run(&Src::Walk { root, rec }, cx);
                }
            };
            let snap = &loaded.snap;
            // A path relative to the mount point -> the directory in the index.
            let resolve_in = |rel: &Path| -> Option<u32> {
                match loaded.view_root {
                    Some(r) => snap.resolve_from(r, rel),
                    None => snap.resolve(&m.root.join(rel)),
                }
            };
            let Some(root) = resolve_in(Path::new("")) else { return };
            let view = View {
                point: if m.point == Path::new("/") { Vec::new() } else { m.point.as_os_str().as_bytes().to_vec() },
                root,
                hidden: hidden_dirs(m, cx.mounts, &resolve_in),
                check_access: cx.cfg.image.is_none()
                    && unsafe { libc::getuid() } != 0
                    && !TRUSTED.load(std::sync::atomic::Ordering::Relaxed),
            };
            let resolve = |p: &Path| -> Option<u32> { resolve_in(p.strip_prefix(&m.point).ok()?) };
            let tq = Instant::now();
            let sc = match scope {
                IScope::All => Some(Scope::All),
                IScope::Children(p) => resolve(p).map(Scope::Children),
                IScope::Subtree(p) => resolve(p).map(Scope::Subtree),
            };
            match sc {
                Some(sc) => {
                    snap.search(&view, sc, &cx.pat, cx.sink, cx.cfg.threads);
                    // btrfs: subvolumes and snapshots nested in this one have their own
                    // inode numbers and aren't in its index. Walk the ones in scope.
                    if loaded.view_root.is_some() && !matches!(scope, IScope::Children(_)) {
                        for (dir, name) in snap.nested_subvolumes() {
                            let Some(mut p) = snap.path_in_view(&view, dir) else { continue };
                            if p.last() != Some(&b'/') {
                                p.push(b'/');
                            }
                            p.extend_from_slice(&name);
                            let p = PathBuf::from(std::ffi::OsStr::from_bytes(&p));
                            let wanted = match scope {
                                IScope::Subtree(top) => p.starts_with(top),
                                _ => true,
                            };
                            if wanted && !cx.prune.contains(&p) {
                                walk::walk(p, true, &cx.prune, &cx.pat, cx.sink, cx.cfg.threads);
                            }
                        }
                    }
                }
                None => {
                    // Not in the database (yet): walk it.
                    if let IScope::Children(p) | IScope::Subtree(p) = scope {
                        if cx.cfg.image.is_none() {
                            let rec = matches!(scope, IScope::Subtree(_));
                            walk::walk(p.clone(), rec, &cx.prune, &cx.pat, cx.sink, cx.cfg.threads);
                        }
                    }
                }
            }
            if cx.cfg.stats {
                let r = &loaded.report;
                let nudge = match loaded.nudge {
                    None => "off".to_string(),
                    Some(Some(d)) => format!("committed in {:.1} ms", ms(d)),
                    Some(None) => "timed out (results may lag up to one commit interval)".into(),
                };
                eprintln!(
                    "[{}] db open {:.2} ms (base {:.0} MiB mmap'd, log {} records / {} KiB, overlay {} dirs)\n  nudge: {}\n  catch-up {:.1} ms: {} | {} txns, {} logged blocks, {} dirs re-read, {} removed, {} via getdents, {} patched from {} pieces\n  search {:.1} ms over {} dirs / {} entries",
                    m.point.display(),
                    ms(loaded.open),
                    loaded.snap.base.mapped_bytes() as f64 / 1048576.0,
                    loaded.snap.log_records,
                    loaded.snap.log_bytes / 1024,
                    loaded.snap.overlay_dirs(),
                    nudge,
                    ms(r.elapsed),
                    r.mode,
                    r.txns,
                    r.logged_blocks,
                    r.dirs_reread,
                    r.dirs_removed,
                    r.fallback_dirs,
                    r.dirs_patched,
                    r.pieces_read,
                    ms(tq.elapsed()),
                    snap.dir_count(),
                    snap.entry_count()
                );
            }
        }
    }
}

fn status(cfg: &Cfg, mounts: &[Mount]) -> u8 {
    let dir = cache_dir_for(cfg);
    if cfg.image.is_none() {
        let sock = daemon::socket_path();
        let up = daemon::probe(&sock);
        outln!("daemon: {}", if up { format!("serving queries on {}", sock.display()) } else { "not running (start it with: ffind --watch 2, or ./install.sh --service)".into() });
        if unsafe { libc::geteuid() } != 0 {
            outln!("note: not root, and no daemon answered: the indexes below can't be read from here");
        }
    }
    outln!("database dir: {}", dir.display());
    let mut seen = HashSet::new();
    for m in mounts.iter().filter(|m| mounts::class(&m.fstype) == Class::Ext4) {
        if !seen.insert(m.fs_id()) {
            continue;
        }
        let dev = mounts::device_path(m);
        outln!("\n{} ({} on {})", m.point.display(), m.fstype, dev.display());
        let fs = match ext4::Fs::open(&dev) {
            Ok(f) => f,
            Err(e) => {
                outln!("  cannot read device: {e}  (searches here fall back to walking)");
                continue;
            }
        };
        let files = DbFiles::new(&dir, &fs.sb.uuid_string());
        let j = ext4::journal::Journal::open(&fs).ok().flatten();
        match &j {
            Some(j) => {
                let h = j.head(&fs).ok();
                outln!(
                    "  journal: {} blocks, fast_commit={}, head now pos {} seq {}",
                    j.maxlen,
                    j.fast_commit,
                    h.map_or(0, |h| h.pos),
                    h.map_or(0, |h| h.seq)
                );
            }
            None => outln!("  journal: none (every run sweeps directory inodes)"),
        }
        match Snapshot::open(&files, &fs.sb.uuid) {
            Some(s) => {
                outln!(
                    "  database: {} ({:.1} MiB) + log ({} records, {} KiB): {} dirs, {} entries",
                    files.base.display(),
                    s.base.mapped_bytes() as f64 / 1048576.0,
                    s.log_records,
                    s.log_bytes / 1024,
                    s.dir_count(),
                    s.entry_count()
                );
                let c = ext4::journal::Cursor { pos: s.st.jpos, seq: s.st.jseq };
                let v = match &j {
                    Some(j) if s.st.jvalid => match j.walk(&fs, c) {
                        Ok(ext4::journal::Walk::Unchanged(_)) => "no new transactions".to_string(),
                        Ok(ext4::journal::Walk::Changed { txns, blocks, .. }) => {
                            format!("{txns} transactions ({} blocks) to apply", blocks.len())
                        }
                        Ok(ext4::journal::Walk::Gap) => "journal lapped it: next run sweeps".into(),
                        Err(e) => format!("error: {e}"),
                    },
                    _ => "none: next run sweeps".into(),
                };
                outln!("  cursor: pos {} seq {} -> {v}", s.st.jpos, s.st.jseq);
            }
            None => outln!("  database: none yet (built on first search)"),
        }
    }
    for m in mounts.iter().filter(|m| mounts::class(&m.fstype) == Class::Btrfs) {
        if !seen.insert(m.fs_id()) {
            continue;
        }
        outln!("\n{} (btrfs subvolume {} on {})", m.point.display(), m.root.display(), m.source);
        let src = match BtrfsSrc::open(&m.point) {
            Ok(s) => s,
            Err(e) => {
                outln!("  {e}  (searches here fall back to walking)");
                continue;
            }
        };
        let now = src.sv.generation().unwrap_or(0);
        outln!("  subvolume id {}, current transaction {now}", src.sv.id);
        let files = DbFiles::new(&dir, &src.db_name());
        match Snapshot::open(&files, &src.uuid()) {
            Some(s) => {
                outln!(
                    "  database: {} ({:.1} MiB) + log ({} records, {} KiB): {} dirs, {} entries",
                    files.base.display(),
                    s.base.mapped_bytes() as f64 / 1048576.0,
                    s.log_records,
                    s.log_bytes / 1024,
                    s.dir_count(),
                    s.entry_count()
                );
                outln!("  cursor: transaction {} -> {} to scan; {} nested subvolumes are walked", s.st.txg, now.saturating_sub(s.st.txg) + 1, s.nested_subvolumes().len());
            }
            None => outln!("  database: none yet (built on first search)"),
        }
    }
    for m in mounts.iter().filter(|m| mounts::class(&m.fstype) == Class::Zfs) {
        if !seen.insert(m.fs_id()) {
            continue;
        }
        outln!("\n{} (zfs dataset {})", m.point.display(), m.source);
        let src = match ZfsSrc::open(&m.source, &dir, false) {
            Ok(s) => s,
            Err(e) => {
                outln!("  {e}  (searches here fall back to walking)");
                continue;
            }
        };
        outln!(
            "  pool: {} devices, newest txg {}; dataset last changed in txg {}",
            src.pool.device_paths().len(),
            src.pool.ub.txg,
            src.ds.birth
        );
        let files = DbFiles::new(&dir, &src.db_name());
        match Snapshot::open(&files, &src.uuid()) {
            Some(s) => {
                outln!(
                    "  database: {} ({:.1} MiB) + log ({} records, {} KiB): {} dirs, {} entries",
                    files.base.display(),
                    s.base.mapped_bytes() as f64 / 1048576.0,
                    s.log_records,
                    s.log_bytes / 1024,
                    s.dir_count(),
                    s.entry_count()
                );
                let v = if src.ds.birth <= s.st.txg { "dataset unchanged since".to_string() } else { format!("{} txgs to scan", src.pool.ub.txg - s.st.txg) };
                outln!("  cursor: txg {} -> {v}", s.st.txg);
            }
            None => outln!("  database: none yet (built on first search)"),
        }
    }
    0
}

/// `--follow`: prints creations, deletions and renames, one line each, by comparing the
/// index before and after each poll (the same per-entry catch-up the index uses). A
/// file created and deleted between two polls is never seen:
///
/// ```text
/// + /home/me/new-file
/// - /home/me/old-file
/// > /home/me/draft.txt -> /home/me/final.txt
/// ```
///
/// A path limits it to that directory tree, and a name pattern or `-t` to matching
/// entries. Nothing is written to the databases.
fn follow(cfg: &Cfg) -> u8 {
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("ffind: --follow reads the filesystems' journals directly: run it as root");
        return 2;
    }
    let every = cfg.watch.unwrap_or(Duration::from_secs(1));
    let pat = Pattern::new(cfg.pattern.as_deref(), cfg.icase, cfg.exact);
    let scope = cfg.path.as_ref().map(|p| p.as_os_str().as_bytes().to_vec());
    let wanted = |path: &[u8], t: u8| -> bool {
        if let Some(s) = &scope {
            let inside = path.len() > s.len() && path.starts_with(s) && (s.ends_with(b"/") || path[s.len()] == b'/');
            if !inside {
                return false;
            }
        }
        let name = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
        cfg.out.type_ok(t) && pat.match_name(name) && (!pat.needs_path() || pat.match_path(path))
    };
    type Key = (u32, u32, String);
    let mut state: HashMap<Key, (Mount, Loaded)> = HashMap::new();
    let mut failed: HashSet<PathBuf> = HashSet::new();
    let mut first = true;
    loop {
        let t0 = Instant::now();
        let mounts = mounts::read();
        // Everything indexed, whatever PATH is: a rename can cross in or out of it.
        let all = Cfg { path: None, ..parse_args(vec!["-q".into(), "-t".into(), "f".into()]).expect("default arguments") };
        let (srcs, _) = plan(&all, &mounts);
        let dbs = Dbs {
            cells: Mutex::new(HashMap::new()),
            cache_dir: cache_dir_for(cfg),
            threads: cfg.threads,
            rebuild: false,
            live: true,
            // Polling every second must not force a commit every second: changes show
            // up when the filesystem commits by itself, unless --sync-wait is given.
            nudges: if cfg.sync_asked && cfg.sync_wait.is_some() { start_nudges(&srcs) } else { HashMap::new() },
            deadline: t0 + cfg.sync_wait.unwrap_or_default(),
            readonly: true,
            events: Some(Mutex::new(Vec::new())),
        };
        let mut jobs: Vec<(Key, Mount, Option<Loaded>)> = Vec::new();
        for src in &srcs {
            if let Src::Index { m, .. } = src {
                let key = m.fs_id();
                let old = state.remove(&key).map(|e| e.1);
                jobs.push((key, m.clone(), old));
            }
        }
        state.clear();
        let done: Vec<(Key, Mount, Result<Loaded, String>)> = std::thread::scope(|s| {
            let ids: Vec<(Key, Mount)> = jobs.iter().map(|j| (j.0.clone(), j.1.clone())).collect();
            let handles: Vec<_> = jobs
                .into_iter()
                .map(|(key, m, old)| {
                    let dbs = &dbs;
                    s.spawn(move || {
                        let r = match old {
                            Some(mut l) => dbs.catch_up(&m, &mut l).map(|_| l),
                            None => dbs.load(&m),
                        };
                        let r = r.map(|mut l| {
                            if matches!(l.src, Source::Btrfs(_)) {
                                l.src = Source::Closed;
                            }
                            l
                        });
                        (key, m, r)
                    })
                })
                .collect();
            // A panic in one filesystem's reader (corrupt or hostile metadata) costs that
            // filesystem its in-memory state, which is reloaded next time: not the daemon.
            handles
                .into_iter()
                .zip(ids)
                .map(|(h, (key, m))| h.join().unwrap_or_else(|_| (key, m, Err("internal error while reading this filesystem (see the log)".into()))))
                .collect()
        });
        for (key, m, r) in done {
            match r {
                Ok(l) => {
                    failed.remove(&m.point);
                    state.insert(key, (m, l));
                }
                Err(e) => {
                    if failed.insert(m.point.clone()) && !cfg.quiet {
                        eprintln!("ffind: {}: {e}", m.point.display());
                    }
                }
            }
        }
        let events = dbs.events.as_ref().map(|e| std::mem::take(&mut *e.lock().unwrap())).unwrap_or_default();
        if first {
            // The first pass only brings the indexes up to now.
            if !cfg.quiet {
                eprintln!("ffind: following {} filesystems (Ctrl-C to stop)", state.len());
            }
            first = false;
        } else {
            use std::io::Write;
            let stdout = std::io::stdout();
            let mut w = stdout.lock();
            let slash = |t: u8| if t == ft::DIR { "/" } else { "" };
            let mut ok = true;
            for e in &events {
                let line: Option<Vec<u8>> = match e {
                    Event::Created { path, ftype } if wanted(path, *ftype) => Some([b"+ ", &path[..], slash(*ftype).as_bytes()].concat()),
                    Event::Deleted { path, ftype } if wanted(path, *ftype) => Some([b"- ", &path[..], slash(*ftype).as_bytes()].concat()),
                    Event::Renamed { from, to, ftype } if wanted(from, *ftype) || wanted(to, *ftype) => {
                        Some([b"> ", &from[..], slash(*ftype).as_bytes(), b" -> ", &to[..], slash(*ftype).as_bytes()].concat())
                    }
                    _ => None,
                };
                if let Some(mut line) = line {
                    line.push(cfg.out.term);
                    ok &= w.write_all(&line).is_ok();
                }
            }
            if !ok || w.flush().is_err() {
                return 0; // the reader went away
            }
        }
        std::thread::sleep(every.saturating_sub(t0.elapsed()));
    }
}

/// The daemon. It keeps every indexed filesystem's database loaded, and current by
/// following its cursor (the jbd2 journal on ext4, transaction groups on ZFS,
/// transaction ids on btrfs) at a fixed interval, never forcing a commit itself.
///
/// As root it also answers searches on a Unix socket. Each query gets a forked worker,
/// which starts with the loaded indexes already in its memory (copy-on-write): no files
/// to reopen and no log to replay. The daemon is single-threaded whenever it forks.
fn watch(cfg: &Cfg, every: Duration) -> u8 {
    if !cfg.quiet {
        eprintln!("ffind: watching indexed filesystems every {:.2} s (Ctrl-C to stop)", every.as_secs_f64());
    }
    let mut lfd = None;
    if unsafe { libc::geteuid() } == 0 && cfg.image.is_none() && std::env::var_os("FFIND_NO_SOCKET").is_none() {
        let path = daemon::socket_path();
        // Started first, while this process is small: workers ask it for commit nudges.
        let mut helper = path.clone().into_os_string();
        helper.push(".nudge");
        if let Err(e) = Nudge::start_helper(Path::new(&helper)) {
            eprintln!("ffind: no nudge helper ({e}): queries fork their own");
        }
        match daemon::listen(&path) {
            Ok(fd) => {
                lfd = Some(fd);
                if !cfg.quiet {
                    eprintln!("ffind: serving queries on {}", path.display());
                }
            }
            Err(e) => eprintln!("ffind: cannot listen on {}: {e}", path.display()),
        }
    }
    type Key = (u32, u32, String);
    let mut state: HashMap<Key, (Mount, Loaded)> = HashMap::new();
    let mut failed: HashSet<PathBuf> = HashSet::new();
    let mut first = true;
    // Running query workers: pid -> uid of the caller.
    let mut workers: HashMap<libc::pid_t, libc::uid_t> = HashMap::new();
    // Accepted queries waiting for a worker: connection, uid, when it arrived.
    let mut queued: std::collections::VecDeque<(libc::c_int, libc::uid_t, Instant)> = std::collections::VecDeque::new();
    loop {
        // 1. Catch up every indexed filesystem (and load the ones that are new).
        let mounts = mounts::read();
        let (srcs, _) = plan(cfg, &mounts);
        let dbs = Dbs {
            cells: Mutex::new(HashMap::new()),
            cache_dir: cache_dir_for(cfg),
            threads: cfg.threads,
            rebuild: cfg.rebuild && first,
            live: true,
            nudges: HashMap::new(),
            deadline: Instant::now(),
            readonly: false,
            events: None,
        };
        let mut jobs: Vec<(Key, Mount, Option<Loaded>)> = Vec::new();
        for src in &srcs {
            if let Src::Index { m, .. } = src {
                let key = m.fs_id();
                let old = state.remove(&key).map(|e| e.1);
                jobs.push((key, m.clone(), old));
            }
        }
        // Whatever is left was unmounted.
        state.clear();
        let done: Vec<(Key, Mount, Result<Loaded, String>)> = std::thread::scope(|s| {
            let ids: Vec<(Key, Mount)> = jobs.iter().map(|j| (j.0.clone(), j.1.clone())).collect();
            let handles: Vec<_> = jobs
                .into_iter()
                .map(|(key, m, old)| {
                    let dbs = &dbs;
                    s.spawn(move || {
                        let r = match old {
                            Some(mut l) => dbs.catch_up(&m, &mut l).map(|_| l),
                            None => dbs.load(&m),
                        };
                        let r = r.map(|mut l| {
                            match dbs.persist(&l, false) {
                                // The file on disk is a new base: map it in place of the
                                // old one (and of the overlay, which it has absorbed).
                                Saved::Base => {
                                    if let Some(snap) = Snapshot::open(&l.files, &l.snap.base.uuid) {
                                        l.snap = snap;
                                    }
                                }
                                Saved::Appended(bytes, records) => {
                                    l.snap.log_bytes += bytes;
                                    l.snap.log_records += records;
                                }
                                Saved::Nothing => {}
                            }
                            l.persist = Persist::Nothing;
                            if matches!(l.src, Source::Btrfs(_)) {
                                l.src = Source::Closed;
                            }
                            l
                        });
                        (key, m, r)
                    })
                })
                .collect();
            // A panic in one filesystem's reader (corrupt or hostile metadata) costs that
            // filesystem its in-memory state, which is reloaded next time: not the daemon.
            handles
                .into_iter()
                .zip(ids)
                .map(|(h, (key, m))| h.join().unwrap_or_else(|_| (key, m, Err("internal error while reading this filesystem (see the log)".into()))))
                .collect()
        });
        for (key, m, r) in done {
            match r {
                Ok(l) => {
                    let rep = &l.report;
                    if cfg.stats && (rep.dirs_reread + rep.dirs_removed > 0 || rep.mode.starts_with("full build")) {
                        eprintln!(
                            "[{}] {}: {} dirs re-read, {} removed in {:.1} ms",
                            m.point.display(),
                            rep.mode,
                            rep.dirs_reread,
                            rep.dirs_removed,
                            ms(rep.elapsed)
                        );
                    }
                    failed.remove(&m.point);
                    state.insert(key, (m, l));
                }
                Err(e) => {
                    if failed.insert(m.point.clone()) && !cfg.quiet {
                        eprintln!("ffind: {}: {e}", m.point.display());
                    }
                }
            }
        }
        first = false;

        // 2. Answer queries until the next poll is due. Polling on time matters more
        //    than never making a query wait: a worker starts from the state of the last
        //    poll, and has to redo by itself everything that changed since.
        let polled = Instant::now();
        loop {
            // SAFETY: plain waitpid on our own children.
            unsafe {
                let mut st = 0;
                loop {
                    let pid = libc::waitpid(-1, &mut st, libc::WNOHANG);
                    if pid <= 0 {
                        break;
                    }
                    workers.remove(&pid);
                }
            }
            let since_poll = polled.elapsed();
            if since_poll >= every {
                break;
            }
            let left = every - since_poll;
            let Some(fd) = lfd else {
                std::thread::sleep(left);
                break;
            };
            // Queries over the limits wait here until one of their user's finishes. With
            // some waiting, look for finished workers often.
            let wait = if queued.is_empty() { left } else { left.min(Duration::from_millis(5)) };
            if let Some(c) = daemon::accept(fd, wait) {
                let uid = daemon::peer_uid(c);
                let mine = queued.iter().filter(|q| Some(q.1) == uid).count();
                match uid {
                    Some(u) if mine < daemon::MAX_QUEUED_PER_UID && queued.len() < daemon::MAX_QUEUED => queued.push_back((c, u, Instant::now())),
                    _ => unsafe {
                        libc::close(c);
                    },
                }
            }
            let running = |u: libc::uid_t| workers.values().filter(|&&w| w == u).count();
            let ready = if workers.len() >= daemon::MAX_WORKERS { None } else { queued.iter().position(|q| running(q.1) < daemon::MAX_PER_UID) };
            let Some((conn, uid, accepted)) = ready.and_then(|i| queued.remove(i)) else { continue };
            // SAFETY: no other thread exists here. The child answers one query from its
            // own copy of the indexes and exits without returning.
            match unsafe { libc::fork() } {
                0 => {
                    unsafe {
                        libc::close(fd);
                        libc::alarm(daemon::WORKER_SECS);
                    }
                    let mine = std::mem::take(&mut state);
                    let code = daemon::handle(conn, move |req| serve_one(req, mine, accepted));
                    unsafe { libc::_exit(code as i32) };
                }
                pid if pid > 0 => {
                    workers.insert(pid, uid);
                }
                _ => {}
            }
            unsafe { libc::close(conn) };
        }
    }
}

fn main() -> ExitCode {
    let t0 = Instant::now();
    // Lossy: a non-UTF-8 argument can't match anything by name anyway, but it must not crash.
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let cfg = match parse_args(args.clone()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ffind: {e}");
            return ExitCode::from(2);
        }
    };
    // Without root we can't read the indexes ourselves: ask the daemon, if one is running.
    let local_only = cfg.image.is_some() || cfg.watch.is_some() || cfg.rebuild || cfg.no_index || cfg.follow;
    if !local_only && unsafe { libc::geteuid() } != 0 && std::env::var_os("FFIND_NO_DAEMON").is_none() {
        if let Some(code) = daemon::client(&daemon::socket_path(), &args) {
            return ExitCode::from(code);
        }
    }
    ExitCode::from(search(cfg, t0, None))
}

/// Starts the commit nudges for the indexed sources. Forks: call before any thread exists.
fn start_nudges(srcs: &[Src]) -> HashMap<(u32, u32), Nudge> {
    let mut nudges = HashMap::new();
    for s in srcs {
        if let Src::Index { m, .. } = s {
            if nudges.contains_key(&m.dev) {
                continue;
            }
            let n = if mounts::class(&m.fstype) == Class::Btrfs {
                // btrfs keeps recent directory updates in memory ("delayed items") until
                // a commit; the tree search only sees them afterwards.
                Nudge::start_btrfs_commit(&m.point)
            } else if mounts::class(&m.fstype) == Class::Zfs {
                Nudge::start_zpool_sync(m.source.split('/').next().unwrap_or(&m.source))
            } else if std::fs::File::open(mounts::device_path(m)).is_ok() {
                Nudge::start(&m.point)
            } else {
                None
            };
            if let Some(n) = n {
                nudges.insert(m.dev, n);
            }
        }
    }
    nudges
}

/// One query from the socket, in a forked worker that is still root. `state` is the
/// daemon's loaded indexes as of its last poll.
fn serve_one(req: daemon::Request, state: HashMap<(u32, u32, String), (Mount, Loaded)>, accepted: Instant) -> u8 {
    let t0 = Instant::now();
    let stats = req.args.iter().any(|a| a == "--stats");
    // Nothing done as root depends on what was asked, except whether to force a commit.
    let wait = match req.args.iter().position(|a| a == "--sync-wait").and_then(|i| req.args.get(i + 1)).and_then(|v| v.parse::<u64>().ok()) {
        _ if req.args.iter().any(|a| a == "--no-sync") => None,
        Some(0) => None,
        Some(ms) => Some(Duration::from_millis(ms.min(30_000))),
        None => Some(Duration::from_millis(100)),
    };
    let mounts = mounts::read();
    let all = match parse_args(vec!["-q".into(), "-t".into(), "f".into()]) {
        Ok(c) => c,
        Err(_) => return 3,
    };
    // `--status` reads the devices and databases, and shows nothing private: answer as root.
    if !req.args.is_empty() && req.args.iter().all(|a| a == "--status" || a == "-q" || a == "--quiet") {
        return status(&all, &mounts);
    }
    // Top the indexes up with whatever changed since the daemon's last poll: nudge a
    // commit, then follow each cursor from the state in memory. Nothing is written.
    let srcs: Vec<Src> = state.values().map(|(m, _)| Src::Index { m: m.clone(), scope: IScope::All }).collect();
    let dbs = Dbs {
        cells: Mutex::new(HashMap::new()),
        cache_dir: cache_dir(),
        threads: all.threads,
        rebuild: false,
        live: true,
        nudges: if wait.is_some() { start_nudges(&srcs) } else { HashMap::new() },
        deadline: t0 + wait.unwrap_or_default(),
        readonly: true,
        events: None,
    };
    let fresh: Vec<((u32, u32, String), Loaded)> = std::thread::scope(|s| {
        let handles: Vec<_> = state
            .into_iter()
            .map(|(key, (m, mut l))| {
                let dbs = &dbs;
                s.spawn(move || {
                    // If this fails the index is still what the daemon had: use that.
                    let _ = dbs.catch_up(&m, &mut l);
                    // Close the devices before the worker becomes the caller: it keeps
                    // only the index in memory (and no btrfs mount is kept busy).
                    l.src = Source::Closed;
                    l.open = Duration::ZERO;
                    (key, l)
                })
            })
            .collect();
        // A filesystem whose reader panicked is left out of this search, with a note.
        handles
            .into_iter()
            .filter_map(|h| match h.join() {
                Ok(r) => Some(r),
                Err(_) => {
                    eprintln!("ffind: an indexed filesystem could not be read (see the daemon's log); results are incomplete");
                    None
                }
            })
            .collect()
    });
    if stats {
        eprintln!("[daemon] worker ready {:.1} ms after the connection; indexes caught up {:.1} ms later", ms(t0 - accepted), ms(t0.elapsed()));
    }
    for (key, l) in fresh {
        let cell: Cell = Arc::new(OnceLock::new());
        let _ = cell.set(Ok(Arc::new(l)));
        dbs.cells.lock().unwrap().insert(key, cell);
    }
    PRELOADED.store(true, std::sync::atomic::Ordering::Relaxed);
    // By default a caller sees only what they could have listed themselves. The
    // daemon's FFIND_GROUP widens that: members of the named group see every name in
    // the index (like Everything's service on Windows), and "*" means every user.
    let group = std::env::var("FFIND_GROUP").unwrap_or_default();
    let trusted = req.uid == 0 || group == "*" || (!group.is_empty() && req.is_member(&group));
    TRUSTED.store(trusted, std::sync::atomic::Ordering::Relaxed);
    // Become the caller. Everything below runs with their permissions only.
    if let Err(e) = req.drop_privileges() {
        eprintln!("ffind: daemon: {e}");
        return 3;
    }
    if std::env::set_current_dir(&req.cwd).is_err() {
        let _ = std::env::set_current_dir("/");
    }
    req.exit_when_client_leaves();
    let mut cfg = match parse_args(req.args.clone()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ffind: {e}");
            return 2;
        }
    };
    if cfg.image.is_some() || cfg.status || cfg.watch.is_some() || cfg.rebuild || cfg.no_index || cfg.follow {
        eprintln!("ffind: that option is not available through the daemon");
        return 2;
    }
    cfg.threads = cfg.threads.min(all.threads);
    search(cfg, t0, Some((mounts, dbs)))
}

/// Set in a daemon worker once the indexes are loaded: they stay usable after the
/// worker has given up root.
static PRELOADED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set in a daemon worker when FFIND_GROUP trusts the caller: index results are not
/// filtered by the caller's permissions. (The worker still runs as the caller, so
/// `stat` details and directory walks stay limited to what they can reach.)
static TRUSTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn search(mut cfg: Cfg, t0: Instant, pre: Option<(Vec<Mount>, Dbs)>) -> u8 {
    let (pre_mounts, pre_dbs) = match pre {
        Some((m, d)) => (Some(m), Some(d)),
        None => (None, None),
    };
    // --image skips the per-user filtering (it shows the image's own names). With
    // cap_dac_read_search installed, that would let anyone list any image or device:
    // allow it only for files the real user may read anyway. (access() checks the real
    // uid, not the capability.)
    if let Some((img, _)) = &cfg.image {
        let readable = std::ffi::CString::new(img.as_os_str().as_bytes()).is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::R_OK) } == 0);
        if unsafe { libc::getuid() } != 0 && !readable {
            eprintln!("ffind: {}: not readable by you", img.display());
            return 2;
        }
    }
    let mut mounts = pre_mounts.unwrap_or_else(mounts::read);
    if let Some((img, mp)) = &cfg.image {
        mounts = vec![Mount {
            dev: (0, 0),
            root: PathBuf::from("/"),
            point: mp.clone(),
            fstype: "ext4".into(),
            source: img.to_string_lossy().into_owned(),
            subvol: None,
        }];
    } else if let Some(p) = &cfg.path {
        match std::fs::canonicalize(p) {
            Ok(c) if c.is_dir() => cfg.path = Some(c),
            Ok(_) => {
                eprintln!("ffind: {}: not a directory", p.display());
                return 2;
            }
            Err(e) => {
                eprintln!("ffind: {}: {e}", p.display());
                return 2;
            }
        }
    }
    if cfg.status {
        return status(&cfg, &mounts);
    }
    if cfg.follow {
        return follow(&cfg);
    }
    if let Some(every) = cfg.watch {
        return watch(&cfg, every);
    }
    let (srcs, skipped) = plan(&cfg, &mounts);
    let served = pre_dbs.is_some();
    // Nudge each indexed filesystem we can read to commit its journal. This must happen
    // before any thread is spawned (fork).
    let nudges = if cfg.sync_wait.is_some() && cfg.image.is_none() && !served { start_nudges(&srcs) } else { HashMap::new() };
    let dbs = pre_dbs.unwrap_or_else(|| Dbs {
        cells: Mutex::new(HashMap::new()),
        cache_dir: cache_dir_for(&cfg),
        threads: cfg.threads,
        rebuild: cfg.rebuild,
        // Images are offline, so any superblock write invalidates the cursor. Tests can
        // simulate a live mount to exercise the journal path.
        live: cfg.image.is_none() || std::env::var_os("FFIND_TEST_TRUST_JOURNAL").is_some(),
        nudges,
        deadline: t0 + cfg.sync_wait.unwrap_or_default(),
        readonly: false,
        events: None,
    });
    // SAFETY: isatty on our own stdout.
    cfg.out.escape = cfg.out.term == b'\n' && unsafe { libc::isatty(1) } == 1;
    let (sink, writer) = out::start(cfg.out.clone());
    let cx = Ctx {
        cfg: &cfg,
        mounts: &mounts,
        prune: mounts.iter().map(|m| m.point.clone()).collect(),
        pat: Pattern::new(cfg.pattern.as_deref(), cfg.icase, cfg.exact),
        sink: &sink,
        dbs: &dbs,
        notes: Mutex::new(Vec::new()),
    };
    std::thread::scope(|s| {
        for src in &srcs {
            let cx = &cx;
            s.spawn(move || run(src, cx));
        }
    });
    let matched = sink.matched.load(std::sync::atomic::Ordering::Relaxed);
    let notes = std::mem::take(&mut *cx.notes.lock().unwrap());
    drop(cx);
    sink.close();
    let written = writer.finish();
    if cfg.out.count_only {
        outln!("{matched}");
    }
    // Results are complete: close stdout so pipelines finish while we persist.
    use std::io::Write;
    let _ = std::io::stdout().flush();
    unsafe { libc::close(1) };
    if !cfg.quiet {
        for n in &notes {
            eprintln!("ffind: {n}");
        }
        if matched == 0 && !skipped.is_empty() && cfg.path.is_none() {
            eprintln!(
                "ffind: no matches in indexed filesystems; not searched: {} (use -A, or give a path)",
                skipped.join(", ")
            );
        }
    }
    if cfg.stats && served {
        let unfiltered = TRUSTED.load(std::sync::atomic::Ordering::Relaxed);
        eprintln!("[daemon] answered for uid {}: {}", unsafe { libc::getuid() }, if unfiltered { "unfiltered" } else { "filtered to what this user can list" });
    }
    if cfg.stats {
        eprintln!("[total] {matched} matches, {written} lines written, {:.1} ms to last result", ms(t0.elapsed()));
    }
    if served {
        // A daemon worker exits now: freeing its copy of the indexes one allocation at
        // a time would only make the caller wait.
        std::mem::forget(dbs);
    } else {
        dbs.save_all(cfg.stats);
    }
    if matched > 0 {
        0
    } else {
        1
    }
}
