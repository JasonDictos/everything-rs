//! Result output: many producer threads fill [`Batch`]es, and one writer thread streams them
//! to stdout as they arrive (unordered), or collects and sorts them with `--sort`.

use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;

/// ext4 dirent file-type codes, also used for walked entries.
pub mod ft {
    pub const UNKNOWN: u8 = 0;
    pub const REG: u8 = 1;
    pub const DIR: u8 = 2;
    pub const CHR: u8 = 3;
    pub const BLK: u8 = 4;
    pub const FIFO: u8 = 5;
    pub const SOCK: u8 = 6;
    pub const LNK: u8 = 7;

    pub fn from_std(t: std::fs::FileType) -> u8 {
        use std::os::unix::fs::FileTypeExt;
        if t.is_file() {
            REG
        } else if t.is_dir() {
            DIR
        } else if t.is_symlink() {
            LNK
        } else if t.is_char_device() {
            CHR
        } else if t.is_block_device() {
            BLK
        } else if t.is_fifo() {
            FIFO
        } else if t.is_socket() {
            SOCK
        } else {
            UNKNOWN
        }
    }
    pub fn letter(t: u8) -> char {
        match t {
            REG => 'f',
            DIR => 'd',
            CHR => 'c',
            BLK => 'b',
            FIFO => 'p',
            SOCK => 's',
            LNK => 'l',
            _ => '?',
        }
    }
    pub fn from_letter(c: char) -> Option<u8> {
        Some(match c {
            'f' => REG,
            'd' => DIR,
            'c' => CHR,
            'b' => BLK,
            'p' => FIFO,
            's' => SOCK,
            'l' => LNK,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Cmp {
    Gt(i64),
    Lt(i64),
    Eq(i64),
}

impl Cmp {
    fn test(&self, v: i64) -> bool {
        match *self {
            Cmp::Gt(x) => v > x,
            Cmp::Lt(x) => v < x,
            Cmp::Eq(x) => v == x,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct OutOpts {
    pub term: u8,
    pub long: bool,
    pub count_only: bool,
    pub sort: bool,
    pub limit: Option<u64>,
    /// Bitmask over `ft` codes; 0 = any.
    pub types: u16,
    pub size: Option<Cmp>,
    /// Compared against "seconds ago": `Lt(3600)` = modified within the last hour.
    pub age: Option<Cmp>,
    pub now: i64,
    /// Output goes to a terminal: show control characters in names as `\n`, `\t` or
    /// `\xNN` instead of sending them (a crafted file name could otherwise drive the
    /// terminal of whoever runs the search).
    pub escape: bool,
}

impl OutOpts {
    pub fn needs_stat(&self) -> bool {
        self.long || self.size.is_some() || self.age.is_some()
    }
    #[inline]
    pub fn type_ok(&self, t: u8) -> bool {
        self.types == 0 || t == ft::UNKNOWN || self.types & (1 << t) != 0
    }
}

pub struct Sink {
    tx: SyncSender<Vec<u8>>,
    pub opts: Arc<OutOpts>,
    pub stop: Arc<AtomicBool>,
    pub matched: AtomicU64,
}

pub struct Writer {
    handle: JoinHandle<u64>,
}

impl Writer {
    /// Waits for every batch to be written; returns the number of lines written.
    pub fn finish(self) -> u64 {
        self.handle.join().unwrap_or(0)
    }
}

pub fn start(opts: OutOpts) -> (Sink, Writer) {
    let (tx, rx) = sync_channel::<Vec<u8>>(256);
    let opts = Arc::new(opts);
    let stop = Arc::new(AtomicBool::new(false));
    let w = {
        let opts = opts.clone();
        let stop = stop.clone();
        std::thread::spawn(move || writer(rx, &opts, &stop))
    };
    (Sink { tx, opts, stop, matched: AtomicU64::new(0) }, Writer { handle: w })
}

fn writer(rx: Receiver<Vec<u8>>, opts: &OutOpts, stop: &AtomicBool) -> u64 {
    let stdout = std::io::stdout();
    let mut w = std::io::BufWriter::with_capacity(1 << 16, stdout.lock());
    let term = opts.term;
    let mut lines = 0u64;
    let mut sorted: Vec<Vec<u8>> = Vec::new();
    let limit = if opts.sort { None } else { opts.limit };
    'outer: loop {
        let batch = match rx.try_recv() {
            Ok(b) => b,
            Err(TryRecvError::Empty) => {
                // Idle: push what we have to the terminal or pipe now.
                if w.flush().is_err() {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                match rx.recv() {
                    Ok(b) => b,
                    Err(_) => break,
                }
            }
            Err(TryRecvError::Disconnected) => break,
        };
        if opts.sort {
            sorted.extend(batch.split(|&b| b == term).filter(|l| !l.is_empty()).map(|l| l.to_vec()));
            continue;
        }
        match limit {
            None => {
                lines += memchr::memchr_iter(term, &batch).count() as u64;
                if w.write_all(&batch).is_err() {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
            }
            Some(max) => {
                for line in batch.split_inclusive(|&b| b == term) {
                    if lines >= max {
                        stop.store(true, Ordering::Relaxed);
                        break 'outer;
                    }
                    if w.write_all(line).is_err() {
                        stop.store(true, Ordering::Relaxed);
                        break 'outer;
                    }
                    lines += 1;
                }
            }
        }
    }
    if opts.sort {
        // Long lines start with a fixed-width "t SIZE YYYY-MM-DD HH:MM " prefix: sort by path.
        let skip = if opts.long { LONG_PREFIX } else { 0 };
        let key = |l: &Vec<u8>| -> Vec<u8> { l.get(skip..).unwrap_or(l).to_vec() };
        sorted.sort_unstable_by_key(key);
        sorted.dedup();
        for l in sorted.iter().take(opts.limit.unwrap_or(u64::MAX) as usize) {
            if w.write_all(l).is_err() || w.write_all(&[term]).is_err() {
                break;
            }
            lines += 1;
        }
    }
    let _ = w.flush();
    // Drain so producers blocked on a full channel can exit.
    stop.store(true, Ordering::Relaxed);
    while rx.recv().is_ok() {}
    lines
}

/// Width of the `-l` prefix: type, space, 6-wide size, space, 16-char time, space.
const LONG_PREFIX: usize = 1 + 1 + 6 + 1 + 16 + 1;

fn human(n: u64) -> String {
    const U: [&str; 6] = ["", "K", "M", "G", "T", "P"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < U.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n}")
    } else if v < 10.0 {
        format!("{v:.1}{}", U[u])
    } else {
        format!("{v:.0}{}", U[u])
    }
}

fn fmt_time(secs: i64) -> String {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t: libc::time_t = secs as libc::time_t;
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return "????-??-?? ??:??".into();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

/// A producer-side buffer. Flushes automatically when large and on drop.
pub struct Batch<'a> {
    sink: &'a Sink,
    buf: Vec<u8>,
    n: u64,
}

impl<'a> Batch<'a> {
    pub fn new(sink: &'a Sink) -> Self {
        Batch { sink, buf: Vec::with_capacity(16 << 10), n: 0 }
    }

    pub fn stopped(&self) -> bool {
        self.sink.stop.load(Ordering::Relaxed)
    }

    /// Adds a result. `ftype` comes from the dirent; it's re-derived from stat if needed.
    pub fn add(&mut self, path: &[u8], ftype: u8) {
        let o = &*self.sink.opts;
        if !o.type_ok(ftype) {
            return;
        }
        let mut t = ftype;
        let mut meta = None;
        if o.needs_stat() || (o.types != 0 && ftype == ft::UNKNOWN) {
            match std::fs::symlink_metadata(Path::new(std::ffi::OsStr::from_bytes(path))) {
                Ok(m) => {
                    t = ft::from_std(m.file_type());
                    if !o.type_ok(t) || (o.types != 0 && t == ft::UNKNOWN) {
                        return;
                    }
                    if let Some(c) = o.size {
                        if !c.test(m.len() as i64) {
                            return;
                        }
                    }
                    if let Some(c) = o.age {
                        if !c.test(o.now - m.mtime()) {
                            return;
                        }
                    }
                    meta = Some(m);
                }
                // Gone since it was indexed (or unreadable): skip only if filtering by it.
                Err(_) if o.size.is_some() || o.age.is_some() => return,
                Err(_) => {}
            }
        }
        self.n += 1;
        if o.count_only {
            return;
        }
        if o.long {
            let (size, mtime) = meta.as_ref().map_or((String::from("-"), String::from("-")), |m| {
                (human(m.len()), fmt_time(m.mtime()))
            });
            // Fixed width even without stat data: the app and --sort rely on it.
            let _ = write!(self.buf, "{} {:>6} {:>16} ", ft::letter(t), size, mtime);
        }
        if o.escape && path.iter().any(|&b| b < 0x20 || b == 0x7f) {
            for &b in path {
                match b {
                    b'\n' => self.buf.extend_from_slice(b"\\n"),
                    b'\t' => self.buf.extend_from_slice(b"\\t"),
                    b'\r' => self.buf.extend_from_slice(b"\\r"),
                    0..0x20 | 0x7f => {
                        let _ = write!(self.buf, "\\x{b:02x}");
                    }
                    _ => self.buf.push(b),
                }
            }
        } else {
            self.buf.extend_from_slice(path);
        }
        self.buf.push(o.term);
        if self.buf.len() >= 32 << 10 {
            self.flush();
        }
    }

    pub fn flush(&mut self) {
        if self.n > 0 {
            self.sink.matched.fetch_add(self.n, Ordering::Relaxed);
            self.n = 0;
        }
        if !self.buf.is_empty() {
            let b = std::mem::replace(&mut self.buf, Vec::with_capacity(16 << 10));
            if self.sink.tx.send(b).is_err() {
                self.sink.stop.store(true, Ordering::Relaxed);
            }
        }
    }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

impl Sink {
    pub fn close(self) {
        drop(self.tx);
    }
}
