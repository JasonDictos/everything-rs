//! fe: instant file-name search for Linux.
//!
//! ext2/3/4 filesystems are indexed from raw metadata and kept current through a cursor
//! on the jbd2 journal. Everything else is walked in parallel, like `find`.

use fe::glob::Pattern;
use fe::index::{self, Base, DbFiles, Kid, Report, Scope, Snapshot, View};
use fe::mounts::{self, Class, Mount};
use fe::nudge::Nudge;
use fe::out::{self, ft, Cmp, OutOpts, Sink};
use fe::walk;
use std::collections::{HashMap, HashSet};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};


const HELP: &str = r#"fe - instant file-name search (ext4 metadata index + journal cursor)

USAGE
  fe [OPTIONS] <NAME>            search every indexed filesystem
  fe [OPTIONS] <PATH>            list PATH's entries (-r: everything below)
  fe [OPTIONS] <PATH> <NAME>     search in PATH (-r: and below)

NAME
  word          substring of the file name            readme      -> README.md (with -a)
  glob          * ? [a-z] [!x] over the whole name    '*.rs'  'IMG_????.jpg'
  path glob     contains '/': matched against the full path, on component boundaries;
                * and ? stay inside one component, ** spans any depth
                'src/*.rs'   'include/**/stdio.h'   '/home/*/.ssh/id_*'
  A NAME with no wildcards is a substring; -x makes it the exact whole name.

OPTIONS
  -r, --recursive      with PATH: descend into subdirectories (global search always does)
  -a, --ignore-case    case-insensitive (ASCII fast path, Unicode-aware for non-ASCII)
  -x, --exact          plain NAME must equal the whole file name
  -t, --type LIST      only these types: f d l b c p s (comma-separated: -t f,l)
  -l, --long           type, size, mtime, path (stats each result)
      --size SPEC      +N bigger than, -N smaller than, N exactly; units k M G T (1024)
      --mtime SPEC     -N modified within, +N older than; units s m h d w (default d)
  -n, --limit N        stop after N results
  -s, --sort           sort output by path (otherwise streamed as found)
  -c, --count          print only the number of matches
  -0, --null           NUL-terminate results (for xargs -0)
  -A, --all-fs         global search also walks non-indexed filesystems (zfs, xfs, ...)
      --no-index       never use the raw index (pure parallel walk)
      --rebuild        discard saved indexes and rebuild
      --status         show index and journal-cursor state for each ext4 filesystem
      --stats          timing breakdown on stderr
      --no-sync        don't nudge ext4 to commit its journal first (results may lag ~5 s)
      --sync-wait MS   how long to wait for that commit (default 100)
  -j, --threads N      worker threads (default: CPUs, max 32)
  -q, --quiet          no notes on stderr
      --image IMG[:MOUNTPOINT]   (testing) search an ext4 image as if mounted there

EXAMPLES
  fe nginx.conf                         where is it, on any disk
  fe -a '*.pdf' -n 20                   first 20 PDFs, any case
  fe ~/src '*.rs' -r -c                 how many Rust files under ~/src
  fe / -r -t d -x node_modules          every node_modules dir
  fe 'include/**/openssl/*.h'           headers in any include tree
  fe '/home/*/.ssh/id_*'                every user's SSH keys
  fe --size +1G -l '*'                  every file over 1 GiB, with sizes
  fe --mtime -15m -t f '*'              files changed in the last 15 minutes
  fe -0 -t f '*.orig' | xargs -0 rm     delete leftover .orig files
  fe . -r '*.log' --mtime +30d          old logs below the current dir
  fe /etc                               list /etc (instant, from the index)
  fe -A -a 'invoice*2025'               include ZFS/XFS mounts (walked)
  vim "$(fe -x -n1 Cargo.toml)"         open the first exact match
  fe -s -t f '*.desktop' | fzf          pick one interactively

HOW IT WORKS (no daemon)
  ext2/3/4: the first run reads inode tables + directory blocks straight from the block
  device (needs root, or: sudo setcap cap_dac_read_search+ep "$(command -v fe)")
  into an on-disk database: an mmap'ed base searched in place, plus an append-only log.
  Every run nudges ext4 to commit its journal (syncfs in a detached helper, bounded
  wait), follows the jbd2 journal from the saved cursor, re-reads only directories whose
  inodes were logged, and appends that change to the log. If the journal lapped the
  cursor, or after an fsck, it re-checks every directory inode instead.
  Other filesystems, or ext4 without permission: a parallel getdents walk, like find.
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

fn parse_args() -> Result<Cfg, String> {
    let mut cfg = Cfg {
        path: None,
        pattern: None,
        recursive: false,
        icase: false,
        exact: false,
        all_fs: false,
        no_index: false,
        rebuild: false,
        status: false,
        stats: false,
        quiet: false,
        threads: ext4::par::default_threads(),
        image: None,
        sync_wait: Some(Duration::from_millis(100)),
        out: OutOpts { term: b'\n', ..Default::default() },
    };
    let mut pos: Vec<String> = Vec::new();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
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
                println!("fe {}", env!("CARGO_PKG_VERSION"));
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
            "--no-index" => cfg.no_index = true,
            "--rebuild" => cfg.rebuild = true,
            "--status" => cfg.status = true,
            "--stats" => cfg.stats = true,
            "--quiet" => cfg.quiet = true,
            "--no-sync" => cfg.sync_wait = None,
            "--sync-wait" => {
                let ms: u64 = val(&a, &mut args)?.parse().map_err(|_| "bad --sync-wait".to_string())?;
                cfg.sync_wait = (ms > 0).then(|| Duration::from_millis(ms));
            }
            "-t" | "--type" => {
                for c in val(&a, &mut args)?.split(',').flat_map(|s| s.trim().chars()) {
                    let t = ft::from_letter(c).ok_or(format!("unknown type '{c}' (use f d l b c p s)"))?;
                    cfg.out.types |= 1 << t;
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
        0 if cfg.status => {}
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
}

enum Persist {
    Nothing,
    Base,
    Append(Vec<u8>),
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
}

fn cache_dir() -> PathBuf {
    if unsafe { libc::geteuid() } == 0 {
        return PathBuf::from("/var/cache/fe");
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("fe")
}

fn cache_dir_for(cfg: &Cfg) -> PathBuf {
    match &cfg.image {
        Some((img, _)) => img.parent().unwrap_or(Path::new(".")).join(".fe-test-cache"),
        None => cache_dir(),
    }
}

/// Compact when the log is large relative to the base, or the overlay is big.
fn wants_compaction(s: &Snapshot) -> bool {
    if std::env::var_os("FE_TEST_COMPACT").is_some() {
        return true;
    }
    let base = s.base.mapped_bytes() as u64;
    s.log_bytes > (base / 8).max(8 << 20) || s.overlay_dirs() > (s.base.dirs().len() / 8).max(4096)
}

impl Dbs {
    fn get(&self, m: &Mount) -> Result<Arc<Loaded>, String> {
        let key = (m.dev.0, m.dev.1, m.source.clone());
        let cell = self.cells.lock().unwrap().entry(key).or_default().clone();
        cell.get_or_init(|| self.load(m).map(Arc::new)).clone()
    }

    fn load(&self, m: &Mount) -> Result<Loaded, String> {
        let t = Instant::now();
        let dev = mounts::device_path(m);
        let fs = ext4::Fs::open(&dev).map_err(|e| format!("cannot read {}: {e}", dev.display()))?;
        {
            use std::os::unix::fs::DirBuilderExt;
            let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.cache_dir);
        }
        let files = DbFiles::new(&self.cache_dir, &fs.sb.uuid_string());
        // One writer per database at a time; concurrent runs still search, but don't persist.
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&files.lock)
            .ok()
            .filter(|f| f.try_lock().is_ok());
        let point = m.point.clone();
        let bind_root = m.root != Path::new("/");
        let fallback = move |ip: &[u8]| -> Option<Vec<Kid>> {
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
                        ino: e.ino() as u32,
                        ftype: e.file_type().map(ft::from_std).unwrap_or(ft::UNKNOWN),
                        name: e.file_name().as_bytes().into(),
                    })
                    .collect(),
            )
        };
        let snap = if self.rebuild { None } else { Snapshot::open(&files, &fs.sb.uuid) };
        let open = t.elapsed();
        // The journal must hold everything up to "now": wait (briefly) for the nudge.
        let nudge = self.nudges.get(&m.dev).map(|n| n.wait(self.deadline));
        let rebuild = |why: String| -> Result<Loaded, String> {
            let (snap, mut report) = Snapshot::build(&fs, self.threads, &fallback).map_err(|e| e.to_string())?;
            report.mode = why;
            Ok(Loaded { snap, files: DbFiles::new(&self.cache_dir, &fs.sb.uuid_string()), report, open, nudge, persist: Persist::Base, lock: None })
        };
        let mut loaded = match snap {
            None => rebuild("full build (no database yet)".into())?,
            Some(mut snap) => match snap.catch_up(&fs, self.live, self.threads, &fallback) {
                Ok((report, delta)) => {
                    let persist = match delta {
                        Some(d) => {
                            let bytes = Snapshot::encode_delta(&d);
                            snap.apply(d);
                            Persist::Append(bytes)
                        }
                        None => Persist::Nothing,
                    };
                    Loaded { snap, files: DbFiles::new(&self.cache_dir, &fs.sb.uuid_string()), report, open, nudge, persist, lock: None }
                }
                Err(e) => rebuild(format!("full build (catch-up failed: {e})"))?,
            },
        };
        loaded.files = files;
        loaded.lock = lock;
        Ok(loaded)
    }

    fn save_all(&self, stats: bool) {
        let cells: Vec<Cell> = self.cells.lock().unwrap().values().cloned().collect();
        for c in cells {
            let Some(Ok(l)) = c.get() else { continue };
            if l.lock.is_none() {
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
                Persist::Nothing if std::env::var_os("FE_TEST_COMPACT").is_some() && l.snap.overlay_dirs() > 0 => {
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
    let usable = |m: &Mount| mounts::class(&m.fstype) == Class::Ext4 && !cfg.no_index;
    match &cfg.path {
        None => {
            let mut seen = HashSet::new();
            let mut ext: Vec<&Mount> = mounts.iter().filter(|m| usable(m)).collect();
            ext.sort_by_key(|m| (m.root != Path::new("/"), m.point.as_os_str().len()));
            for m in ext {
                if seen.insert((m.dev, m.source.clone())) {
                    srcs.push(Src::Index { m: m.clone(), scope: IScope::All });
                }
            }
            for m in mounts {
                match mounts::class(&m.fstype) {
                    Class::Local | Class::Ext4 if cfg.no_index || (cfg.all_fs && !usable(m)) => {
                        srcs.push(Src::Walk { root: m.point.clone(), rec: true });
                    }
                    Class::Local => skipped.push(format!("{} ({})", m.point.display(), m.fstype)),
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
                    match mounts::class(&n.fstype) {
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
fn hidden_dirs(s: &Snapshot, m: &Mount, mounts: &[Mount]) -> HashSet<u32> {
    let mut h = HashSet::new();
    for n in mounts::below(mounts, &m.point) {
        if let Ok(rel) = n.point.strip_prefix(&m.point) {
            if let Some(ino) = s.resolve(&m.root.join(rel)) {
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
                        "{e}\n  -> walked {} instead. For the instant index run as root, or:\n     sudo setcap cap_dac_read_search+ep \"$(command -v fe)\"",
                        root.display()
                    ));
                    return run(&Src::Walk { root, rec }, cx);
                }
            };
            let snap = &loaded.snap;
            let Some(root) = snap.resolve(&m.root) else { return };
            let view = View {
                point: if m.point == Path::new("/") { Vec::new() } else { m.point.as_os_str().as_bytes().to_vec() },
                root,
                hidden: hidden_dirs(snap, m, cx.mounts),
                check_access: cx.cfg.image.is_none() && unsafe { libc::getuid() } != 0,
            };
            let resolve = |p: &Path| -> Option<u32> {
                let rel = p.strip_prefix(&m.point).ok()?;
                snap.resolve(&m.root.join(rel))
            };
            let tq = Instant::now();
            let sc = match scope {
                IScope::All => Some(Scope::All),
                IScope::Children(p) => resolve(p).map(Scope::Children),
                IScope::Subtree(p) => resolve(p).map(Scope::Subtree),
            };
            match sc {
                Some(sc) => snap.search(&view, sc, &cx.pat, cx.sink, cx.cfg.threads),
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

fn status(cfg: &Cfg, mounts: &[Mount]) -> ExitCode {
    let dir = cache_dir_for(cfg);
    println!("database dir: {}", dir.display());
    let mut seen = HashSet::new();
    for m in mounts.iter().filter(|m| mounts::class(&m.fstype) == Class::Ext4) {
        if !seen.insert(m.dev) {
            continue;
        }
        let dev = mounts::device_path(m);
        println!("\n{} ({} on {})", m.point.display(), m.fstype, dev.display());
        let fs = match ext4::Fs::open(&dev) {
            Ok(f) => f,
            Err(e) => {
                println!("  cannot read device: {e}  (searches here fall back to walking)");
                continue;
            }
        };
        let files = DbFiles::new(&dir, &fs.sb.uuid_string());
        let j = ext4::journal::Journal::open(&fs).ok().flatten();
        match &j {
            Some(j) => {
                let h = j.head(&fs).ok();
                println!(
                    "  journal: {} blocks, fast_commit={}, head now pos {} seq {}",
                    j.maxlen,
                    j.fast_commit,
                    h.map_or(0, |h| h.pos),
                    h.map_or(0, |h| h.seq)
                );
            }
            None => println!("  journal: none (every run sweeps directory inodes)"),
        }
        match Snapshot::open(&files, &fs.sb.uuid) {
            Some(s) => {
                println!(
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
                println!("  cursor: pos {} seq {} -> {v}", s.st.jpos, s.st.jseq);
            }
            None => println!("  database: none yet (built on first search)"),
        }
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let t0 = Instant::now();
    let mut cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("fe: {e}");
            return ExitCode::from(2);
        }
    };
    let mut mounts = mounts::read();
    if let Some((img, mp)) = &cfg.image {
        mounts = vec![Mount {
            dev: (0, 0),
            root: PathBuf::from("/"),
            point: mp.clone(),
            fstype: "ext4".into(),
            source: img.to_string_lossy().into_owned(),
        }];
    } else if let Some(p) = &cfg.path {
        match std::fs::canonicalize(p) {
            Ok(c) if c.is_dir() => cfg.path = Some(c),
            Ok(_) => {
                eprintln!("fe: {}: not a directory", p.display());
                return ExitCode::from(2);
            }
            Err(e) => {
                eprintln!("fe: {}: {e}", p.display());
                return ExitCode::from(2);
            }
        }
    }
    if cfg.status {
        return status(&cfg, &mounts);
    }
    let (srcs, skipped) = plan(&cfg, &mounts);
    // Nudge each indexed filesystem we can read to commit its journal. This must happen
    // before any thread is spawned (fork).
    let mut nudges = HashMap::new();
    if let (Some(_), None) = (cfg.sync_wait, &cfg.image) {
        for s in &srcs {
            if let Src::Index { m, .. } = s {
                if !nudges.contains_key(&m.dev) && std::fs::File::open(mounts::device_path(m)).is_ok() {
                    if let Some(n) = Nudge::start(&m.point) {
                        nudges.insert(m.dev, n);
                    }
                }
            }
        }
    }
    let dbs = Dbs {
        cells: Mutex::new(HashMap::new()),
        cache_dir: cache_dir_for(&cfg),
        threads: cfg.threads,
        rebuild: cfg.rebuild,
        // Images are offline, so any superblock write invalidates the cursor. Tests can
        // simulate a live mount to exercise the journal path.
        live: cfg.image.is_none() || std::env::var_os("FE_TEST_TRUST_JOURNAL").is_some(),
        nudges,
        deadline: t0 + cfg.sync_wait.unwrap_or_default(),
    };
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
        println!("{matched}");
    }
    // Results are complete: close stdout so pipelines finish while we persist.
    use std::io::Write;
    let _ = std::io::stdout().flush();
    unsafe { libc::close(1) };
    if !cfg.quiet {
        for n in &notes {
            eprintln!("fe: {n}");
        }
        if matched == 0 && !skipped.is_empty() && cfg.path.is_none() {
            eprintln!(
                "fe: no matches in indexed filesystems; not searched: {} (use -A, or give a path)",
                skipped.join(", ")
            );
        }
    }
    if cfg.stats {
        eprintln!("[total] {matched} matches, {written} lines written, {:.1} ms to last result", ms(t0.elapsed()));
    }
    dbs.save_all(cfg.stats);
    if matched > 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
