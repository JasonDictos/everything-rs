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
                'src/*.rs'   'include/**/stdio.h'   '/home/*/.ssh/id_*'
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
  -j, --threads N      worker threads (default: CPUs, max 32)
  -q, --quiet          no notes on stderr
      --image IMG[:MOUNTPOINT]   (testing) search an ext4 image as if mounted there

EXAMPLES
  ffind nginx.conf                         where is it, on any disk
  ffind -a '*.pdf' -n 20                   first 20 PDFs, any case
  ffind ~/src '*.rs' -r -c                 how many Rust files under ~/src
  ffind / -r -t d node_modules             every node_modules dir
  ffind 'include/**/openssl/*.h'           headers in any include tree
  ffind '/home/*/.ssh/id_*'                every user's SSH keys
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
  Nested subvolumes and snapshots are walked. `syncfs` is the commit nudge.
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
    /// Daemon mode: follow every indexed filesystem at this interval.
    watch: Option<Duration>,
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
        watch: None,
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
        0 if cfg.status || cfg.watch.is_some() => {}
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

struct Loaded {
    snap: Snapshot,
    files: DbFiles,
    report: Report,
    open: Duration,
    nudge: Option<Option<Duration>>,
    /// What to persist: a whole new base, or one log record.
    persist: Persist,
    lock: Option<std::fs::File>,
    /// btrfs: the index directory mounted at the mount point (the index covers the whole
    /// subvolume, and mountinfo's root there is a path in the top-level volume).
    view_root: Option<u32>,
}

enum Persist {
    Nothing,
    Base,
    Append(Vec<u8>),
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
    s.log_bytes > (base / 8).max(8 << 20) || s.overlay_dirs() > (s.base.dirs().len() / 8).max(4096) || s.log_records > 4096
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

    /// ZFS: open the pool's devices, then follow transaction groups from the saved txg.
    fn load_zfs(&self, m: &Mount) -> Result<Loaded, String> {
        let t = Instant::now();
        {
            use std::os::unix::fs::DirBuilderExt;
            let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.cache_dir);
        }
        let mut src = ZfsSrc::open(&m.source, &self.cache_dir, self.rebuild)?;
        let files = DbFiles::new(&self.cache_dir, &src.db_name());
        let lock = if self.readonly { None } else { Dbs::lock(&files) };
        let root_obj = src.ds.root;
        let fallback = list_via_mount(m, move |i| {
            // Same numbering as the index: the root and number 2 trade places.
            (if i == root_obj { index::ROOT_INO as u64 } else if i == index::ROOT_INO as u64 { root_obj } else { i }) as u32
        });
        let snap = if self.rebuild { None } else { Snapshot::open(&files, &src.uuid()) };
        let open = t.elapsed();
        // The nudge forces a txg out; pick up the uberblock it wrote.
        let nudge = self.nudges.get(&m.dev).map(|n| n.wait(self.deadline));
        src.refresh()?;
        let mut caught = None;
        let mut why = "full build (no database yet)".to_string();
        if let Some(snap) = &snap {
            for attempt in 0..40 {
                match snap.catch_up_zfs(&src, self.threads, &fallback) {
                    Ok(r) => {
                        caught = Some(r);
                        break;
                    }
                    Err(Stop::Rebuild(e)) => {
                        why = format!("full build ({e})");
                        break;
                    }
                    // Blocks were rewritten under us: a newer uberblock is out or due.
                    Err(Stop::Stale) => {
                        why = "full build (the pool kept changing under the catch-up)".into();
                        if attempt > 0 {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        src.refresh()?;
                    }
                }
            }
        }
        match (snap, caught) {
            (Some(mut snap), Some((report, delta))) => {
                let persist = match delta {
                    Some(d) => {
                        let bytes = snap.encode_delta(&d);
                        snap.apply(d);
                        Persist::Append(bytes)
                    }
                    None => Persist::Nothing,
                };
                Ok(Loaded { snap, files, report, open, nudge, persist, lock, view_root: None })
            }
            _ => {
                let (snap, mut report) = Snapshot::build_zfs(&mut src, self.threads, &fallback)?;
                report.mode = why;
                Ok(Loaded { snap, files, report, open, nudge, persist: Persist::Base, lock, view_root: None })
            }
        }
    }

    /// btrfs: read the live tree through the kernel, following transaction ids.
    fn load_btrfs(&self, m: &Mount) -> Result<Loaded, String> {
        let t = Instant::now();
        {
            use std::os::unix::fs::DirBuilderExt;
            let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.cache_dir);
        }
        let src = BtrfsSrc::open(&m.point)?;
        let view_root = src.sv.opened_ino().ok().and_then(bindex::index_ino);
        let files = DbFiles::new(&self.cache_dir, &src.db_name());
        let lock = if self.readonly { None } else { Dbs::lock(&files) };
        let snap = if self.rebuild { None } else { Snapshot::open(&files, &src.uuid()) };
        let open = t.elapsed();
        let nudge = self.nudges.get(&m.dev).map(|n| n.wait(self.deadline));
        let mut why = "full build (no database yet)".to_string();
        if let Some(mut snap) = snap {
            match snap.catch_up_btrfs(&src, self.threads) {
                Ok((report, delta)) => {
                    let persist = match delta {
                        Some(d) => {
                            let bytes = snap.encode_delta(&d);
                            snap.apply(d);
                            Persist::Append(bytes)
                        }
                        None => Persist::Nothing,
                    };
                    return Ok(Loaded { snap, files, report, open, nudge, persist, lock, view_root });
                }
                Err(e) => why = format!("full build ({e})"),
            }
        }
        let (snap, mut report) = Snapshot::build_btrfs(&src, self.threads)?;
        report.mode = why;
        Ok(Loaded { snap, files, report, open, nudge, persist: Persist::Base, lock, view_root })
    }

    fn load(&self, m: &Mount) -> Result<Loaded, String> {
        match mounts::class(&m.fstype) {
            Class::Zfs => return self.load_zfs(m),
            Class::Btrfs => return self.load_btrfs(m),
            _ => {}
        }
        let t = Instant::now();
        let dev = mounts::device_path(m);
        let fs = ext4::Fs::open(&dev).map_err(|e| format!("cannot read {}: {e}", dev.display()))?;
        {
            use std::os::unix::fs::DirBuilderExt;
            let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.cache_dir);
        }
        let files = DbFiles::new(&self.cache_dir, &fs.sb.uuid_string());
        let lock = if self.readonly { None } else { Dbs::lock(&files) };
        let fallback = list_via_mount(m, |i| i as u32);
        let snap = if self.rebuild { None } else { Snapshot::open(&files, &fs.sb.uuid) };
        let open = t.elapsed();
        // The journal must hold everything up to "now": wait (briefly) for the nudge.
        let nudge = self.nudges.get(&m.dev).map(|n| n.wait(self.deadline));
        let rebuild = |why: String| -> Result<Loaded, String> {
            let (snap, mut report) = Snapshot::build(&fs, self.threads, &fallback).map_err(|e| e.to_string())?;
            report.mode = why;
            Ok(Loaded { snap, files: DbFiles::new(&self.cache_dir, &fs.sb.uuid_string()), report, open, nudge, persist: Persist::Base, lock: None, view_root: None })
        };
        let mut loaded = match snap {
            None => rebuild("full build (no database yet)".into())?,
            Some(mut snap) => match snap.catch_up(&fs, self.live, self.threads, &fallback) {
                Ok((report, delta)) => {
                    let persist = match delta {
                        Some(d) => {
                            let bytes = snap.encode_delta(&d);
                            snap.apply(d);
                            Persist::Append(bytes)
                        }
                        None => Persist::Nothing,
                    };
                    Loaded { snap, files: DbFiles::new(&self.cache_dir, &fs.sb.uuid_string()), report, open, nudge, persist, lock: None, view_root: None }
                }
                Err(e) => rebuild(format!("full build (catch-up failed: {e})"))?,
            },
        };
        loaded.files = files;
        loaded.lock = lock;
        Ok(loaded)
    }

    /// Persists what the loaded databases caught up on. `want` can hold a database back
    /// (the daemon batches small changes rather than writing on every poll).
    fn save_all(&self, stats: bool, want: &mut dyn FnMut(&(u32, u32, String), &Loaded) -> bool) {
        let cells: Vec<((u32, u32, String), Cell)> = self.cells.lock().unwrap().iter().map(|(k, c)| (k.clone(), c.clone())).collect();
        for (key, c) in cells {
            let Some(Ok(l)) = c.get() else { continue };
            if l.lock.is_none() || !want(&key, l) {
                continue;
            }
            let t = Instant::now();
            let write_base = |a: &index::Arrays, what: &str| {
                let gen = index::new_gen();
                let r = Base::write(&l.files.base, a, l.snap.base.uuid, gen, &l.snap.st)
                    .and_then(|_| index::new_log(&l.files.log, gen));
                if stats {
                    eprintln!(
                        "[save] {what} {} ({} dirs, {} entries) in {:.1} ms{}",
                        l.files.base.display(),
                        a.dirs.len(),
                        a.ino.len(),
                        t.elapsed().as_secs_f64() * 1e3,
                        r.err().map(|e| format!(" FAILED: {e}")).unwrap_or_default()
                    );
                }
            };
            match &l.persist {
                Persist::Nothing if std::env::var_os("FFIND_TEST_COMPACT").is_some() && l.snap.overlay_dirs() > 0 => {
                    write_base(&l.snap.compact(), "compacted base")
                }
                Persist::Nothing => {}
                Persist::Base => match l.snap.owned_arrays() {
                    Some(a) => write_base(a, "new base"),
                    None => write_base(&l.snap.compact(), "new base"),
                },
                Persist::Append(bytes) => {
                    if wants_compaction(&l.snap) {
                        write_base(&l.snap.compact(), "compacted base");
                    } else {
                        let r = index::append_log(&l.files.log, l.snap.base.gen, bytes);
                        if r.is_err() {
                            // Log missing or from another base: fold everything into a new base.
                            write_base(&l.snap.compact(), "rewrote base");
                        } else if stats {
                            eprintln!(
                                "[save] appended {} B to {} in {:.2} ms",
                                bytes.len(),
                                l.files.log.display(),
                                t.elapsed().as_secs_f64() * 1e3
                            );
                        }
                    }
                }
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
                Class::Ext4 => true,
                Class::Zfs | Class::Btrfs => cfg.image.is_none() && zfs_readable(),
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
                    cx.notes.lock().unwrap().push(format!(
                        "{e}\n  -> walked {} instead. For the instant index run as root, or:\n     sudo setcap cap_dac_read_search+ep \"$(command -v ffind)\"",
                        root.display()
                    ));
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
                    "[{}] db open {:.2} ms (base {:.0} MiB mmap'd, log {} records / {} KiB, overlay {} dirs)\n  nudge: {}\n  catch-up {:.1} ms: {} | {} txns, {} logged blocks, {} dirs re-read, {} removed, {} via getdents\n  search {:.1} ms over {} dirs / {} entries",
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

/// Daemon mode: keeps every indexed filesystem's database current by following its
/// cursor (the jbd2 journal on ext4, transaction groups on ZFS) at a fixed interval.
/// Searches then find nothing left to catch up on. It never forces a commit: it follows
/// what the filesystems commit on their own.
fn watch(cfg: &Cfg, every: Duration) -> u8 {
    if !cfg.quiet {
        eprintln!("ffind: watching indexed filesystems every {:.2} s (Ctrl-C to stop)", every.as_secs_f64());
    }
    // The query socket runs in its own single-threaded process, which forks a worker
    // per query. It dies with us, and we exit if it dies, so a supervisor restarts both.
    let mut server = 0;
    if unsafe { libc::geteuid() } == 0 && cfg.image.is_none() && std::env::var_os("FFIND_NO_SOCKET").is_none() {
        let path = daemon::socket_path();
        match daemon::listen(&path) {
            Ok(lfd) => {
                // SAFETY: we are single-threaded here; the child only serves.
                server = unsafe { libc::fork() };
                if server == 0 {
                    daemon::die_with_parent();
                    daemon::serve(lfd, serve_one);
                }
                unsafe { libc::close(lfd) };
                if !cfg.quiet {
                    eprintln!("ffind: serving queries on {}", path.display());
                }
            }
            Err(e) => eprintln!("ffind: cannot listen on {}: {e}", path.display()),
        }
    }
    let mut failed: HashSet<PathBuf> = HashSet::new();
    let mut first = true;
    loop {
        if server > 0 {
            let mut st = 0;
            // SAFETY: plain waitpid on our own child.
            if unsafe { libc::waitpid(server, &mut st, libc::WNOHANG) } == server {
                eprintln!("ffind: the query server exited; stopping");
                return 1;
            }
        }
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
        };
        std::thread::scope(|s| {
            for src in &srcs {
                let Src::Index { m, .. } = src else { continue };
                let (dbs, failed) = (&dbs, &failed);
                s.spawn(move || match dbs.get(m) {
                    Ok(l) => {
                        let r = &l.report;
                        let changed = r.dirs_reread + r.dirs_removed > 0 || matches!(l.persist, Persist::Base);
                        if cfg.stats && changed {
                            eprintln!(
                                "[{}] {}: {} dirs re-read, {} removed in {:.1} ms",
                                m.point.display(),
                                r.mode,
                                r.dirs_reread,
                                r.dirs_removed,
                                ms(r.elapsed)
                            );
                        }
                    }
                    Err(e) if !failed.contains(&m.point) && !cfg.quiet => eprintln!("ffind: {}: {e}", m.point.display()),
                    Err(_) => {}
                });
            }
        });
        for src in &srcs {
            if let Src::Index { m, .. } = src {
                match dbs.get(m) {
                    Ok(_) => failed.remove(&m.point),
                    Err(_) => failed.insert(m.point.clone()),
                };
            }
        }
        // Written on every poll that found a change: a search then skips directories
        // the daemon has already re-read (records are small: see `Snapshot::encode_delta`).
        dbs.save_all(false, &mut |_, _| true);
        first = false;
        std::thread::sleep(every);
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
    let local_only = cfg.image.is_some() || cfg.watch.is_some() || cfg.rebuild || cfg.no_index;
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

/// One query from the socket, in a forked worker that is still root.
fn serve_one(req: daemon::Request) -> u8 {
    let t0 = Instant::now();
    // Load every index while we still may. Nothing here depends on what was asked,
    // except whether to force a commit first.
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
    let (srcs, _) = plan(&all, &mounts);
    let dbs = Dbs {
        cells: Mutex::new(HashMap::new()),
        cache_dir: cache_dir(),
        threads: all.threads,
        rebuild: false,
        live: true,
        nudges: if wait.is_some() { start_nudges(&srcs) } else { HashMap::new() },
        deadline: t0 + wait.unwrap_or_default(),
        readonly: true,
    };
    std::thread::scope(|s| {
        for src in &srcs {
            if let Src::Index { m, .. } = src {
                let dbs = &dbs;
                s.spawn(move || {
                    let _ = dbs.get(m);
                });
            }
        }
    });
    PRELOADED.store(true, std::sync::atomic::Ordering::Relaxed);
    // This is an admin tool that indexes the whole system: by default every caller sees
    // every name, the way Everything's service works on Windows. Setting FFIND_GROUP
    // restricts that to the group's members; other users then only see what they could
    // list themselves.
    let group = std::env::var("FFIND_GROUP").unwrap_or_default();
    let trusted = req.uid == 0 || group.is_empty() || req.is_member(&group);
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
    if cfg.image.is_some() || cfg.status || cfg.watch.is_some() || cfg.rebuild || cfg.no_index {
        eprintln!("ffind: that option is not available through the daemon");
        return 2;
    }
    cfg.threads = cfg.threads.min(all.threads);
    search(cfg, t0, Some((mounts, dbs)))
}

/// Set in a daemon worker once the indexes are loaded: they stay usable after the
/// worker has given up root.
static PRELOADED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set in a daemon worker unless FFIND_GROUP excludes the caller: index results are not
/// filtered by the caller's permissions. (The worker still runs as the caller, so
/// `stat` details and directory walks stay limited to what they can reach.)
static TRUSTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn search(mut cfg: Cfg, t0: Instant, pre: Option<(Vec<Mount>, Dbs)>) -> u8 {
    let (pre_mounts, pre_dbs) = match pre {
        Some((m, d)) => (Some(m), Some(d)),
        None => (None, None),
    };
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
    });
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
    if !served {
        dbs.save_all(cfg.stats, &mut |_, _| true);
    }
    if matched > 0 {
        0
    } else {
        1
    }
}
