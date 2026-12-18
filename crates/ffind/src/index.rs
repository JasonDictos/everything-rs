//! The on-disk database, without a daemon.
//!
//! Each ext4 filesystem has two files in the cache directory:
//!
//! * `<uuid>.db`: the **base**, immutable once written. A 4 KiB header plus page-aligned
//!   flat arrays: directory records (sorted by inode), entry arrays grouped by parent,
//!   and a name arena. It is `mmap`ed and searched in place, so opening costs
//!   microseconds and the page cache keeps it hot between runs. There is no load step.
//! * `<uuid>.log`: an append-only **change log**. Each record holds the directories that
//!   changed (with their full new child lists), the removed directories, and the new
//!   journal cursor, with a CRC32C. A run replays it into an in-memory overlay that is
//!   proportional to change volume, not filesystem size. A torn tail is ignored, and since
//!   the cursor lives in the same record, that run's changes are just re-derived from
//!   the journal.
//!
//! When the log gets large, the base is rewritten (compaction) and the log restarts. A
//! generation number ties each log to its base.
//!
//! Only directories carry change-detection metadata. File attributes are `stat`ed on
//! demand, for matches only.

#[cfg(not(target_endian = "little"))]
compile_error!("the database format assumes a little-endian host");

use crate::glob::Pattern;
use crate::out::{ft, Batch, Sink};
use ext4::crc32c::crc32c;
use ext4::journal::{Cursor, Journal, Walk};
use ext4::par::{self, DirInode, DirRead};
use ext4::Fs;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const NONE: u32 = u32::MAX;
pub const ROOT_INO: u32 = 2;
const BASE_MAGIC: &[u8; 8] = b"FEVRDB03";
const LOG_MAGIC: &[u8; 8] = b"FEVRLOG4";
const PAGE: usize = 4096;

// ---- records -----------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct DirRec {
    pub ino: u32,
    pub parent: u32,
    pub name_ent: u32,
    pub first: u32,
    pub count: u32,
    pub gen: u32,
    pub mtime: i64,
    pub ctime: i64,
}

/// Filesystem identity and journal cursor at the time the data was captured.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct State {
    pub jvalid: bool,
    pub jpos: u32,
    pub jseq: u32,
    pub s_mtime: u32,
    pub s_wtime: u32,
    pub s_mnt_count: u32,
    pub s_lastcheck: u32,
    pub inodes_count: u32,
    pub blocks_count: u64,
    /// Superblock write counter: offline tools (libext2fs) bump it on every write.
    pub kbytes_written: u64,
    /// Unix seconds when the capture started (for the same-tick safety margin).
    pub updated_at: i64,
    /// ZFS: the pool txg the index reflects (the cursor). There, `blocks_count` holds
    /// the birth txg of the dataset's root block, to notice a rollback.
    pub txg: u64,
}

impl State {
    const SIZE: usize = 64;
    fn encode(&self) -> [u8; 64] {
        let mut b = [0u8; 64];
        b[0] = self.jvalid as u8;
        let u = [self.jpos, self.jseq, self.s_mtime, self.s_wtime, self.s_mnt_count, self.s_lastcheck, self.inodes_count];
        for (i, v) in u.iter().enumerate() {
            b[4 + i * 4..8 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        b[32..40].copy_from_slice(&self.blocks_count.to_le_bytes());
        b[40..48].copy_from_slice(&self.updated_at.to_le_bytes());
        b[48..56].copy_from_slice(&self.kbytes_written.to_le_bytes());
        b[56..64].copy_from_slice(&self.txg.to_le_bytes());
        b
    }
    fn decode(b: &[u8]) -> State {
        let u = |i: usize| u32::from_le_bytes(b[4 + i * 4..8 + i * 4].try_into().unwrap());
        State {
            jvalid: b[0] != 0,
            jpos: u(0),
            jseq: u(1),
            s_mtime: u(2),
            s_wtime: u(3),
            s_mnt_count: u(4),
            s_lastcheck: u(5),
            inodes_count: u(6),
            blocks_count: u64::from_le_bytes(b[32..40].try_into().unwrap()),
            updated_at: i64::from_le_bytes(b[40..48].try_into().unwrap()),
            kbytes_written: u64::from_le_bytes(b[48..56].try_into().unwrap()),
            txg: u64::from_le_bytes(b[56..64].try_into().unwrap()),
        }
    }
    fn capture(fs: &Fs, cursor: Option<Cursor>, started: i64) -> State {
        let sb = &fs.sb;
        State {
            jvalid: cursor.is_some(),
            jpos: cursor.map_or(0, |c| c.pos),
            jseq: cursor.map_or(0, |c| c.seq),
            s_mtime: sb.mtime,
            s_wtime: sb.wtime,
            s_mnt_count: sb.mnt_count as u32,
            s_lastcheck: sb.lastcheck,
            inodes_count: sb.inodes_count,
            blocks_count: sb.blocks_count,
            kbytes_written: sb.kbytes_written,
            updated_at: started,
            txg: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    pub ino: u32,
    pub gen: u32,
    pub mtime: i64,
    pub ctime: i64,
}

impl Meta {
    fn of(d: &DirInode) -> Meta {
        Meta { ino: d.inode.ino, gen: d.inode.generation, mtime: d.inode.mtime_full(), ctime: d.inode.ctime_full() }
    }
}

#[derive(Clone, Debug)]
pub struct Kid {
    pub ino: u32,
    pub ftype: u8,
    pub name: Box<[u8]>,
    /// Where in the directory this entry lives: the directory block on ext4, the ZAP
    /// block on ZFS, the entry's index number on btrfs. When the filesystem's journal
    /// says which blocks or index ranges of a directory changed, only the entries
    /// tagged with those are replaced.
    pub tag: u32,
}

#[derive(Clone, Debug)]
pub struct OvDir {
    pub meta: Meta,
    pub kids: Vec<Kid>,
}

/// A changed directory stored as a difference from what the index already holds:
/// how the log records a big directory that gained or lost a few entries.
#[derive(Clone, Debug)]
pub struct DirPatch {
    pub meta: Meta,
    /// Names no longer listed (or listed with a different inode or type).
    pub removed: Vec<Box<[u8]>>,
    pub added: Vec<Kid>,
}

/// One change-log record.
#[derive(Clone, Debug, Default)]
pub struct Delta {
    pub st: State,
    pub removed: Vec<u32>,
    pub dirs: Vec<OvDir>,
    /// Only in records read back from the log; [`Snapshot::apply`] turns them into `dirs`.
    pub patches: Vec<DirPatch>,
}

impl Delta {
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.dirs.is_empty() && self.patches.is_empty()
    }
    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(128 + self.dirs.len() * 64);
        b.extend_from_slice(&self.st.encode());
        b.extend_from_slice(&(self.removed.len() as u32).to_le_bytes());
        for r in &self.removed {
            b.extend_from_slice(&r.to_le_bytes());
        }
        b.extend_from_slice(&(self.dirs.len() as u32).to_le_bytes());
        for d in &self.dirs {
            let m = d.meta;
            b.extend_from_slice(&m.ino.to_le_bytes());
            b.extend_from_slice(&m.gen.to_le_bytes());
            b.extend_from_slice(&m.mtime.to_le_bytes());
            b.extend_from_slice(&m.ctime.to_le_bytes());
            b.extend_from_slice(&(d.kids.len() as u32).to_le_bytes());
            for k in &d.kids {
                b.extend_from_slice(&k.ino.to_le_bytes());
                b.extend_from_slice(&k.tag.to_le_bytes());
                b.push(k.ftype);
                b.push(k.name.len() as u8);
                b.extend_from_slice(&k.name);
            }
        }
        b.extend_from_slice(&(self.patches.len() as u32).to_le_bytes());
        for p in &self.patches {
            let m = p.meta;
            b.extend_from_slice(&m.ino.to_le_bytes());
            b.extend_from_slice(&m.gen.to_le_bytes());
            b.extend_from_slice(&m.mtime.to_le_bytes());
            b.extend_from_slice(&m.ctime.to_le_bytes());
            b.extend_from_slice(&(p.removed.len() as u32).to_le_bytes());
            for n in &p.removed {
                b.push(n.len() as u8);
                b.extend_from_slice(n);
            }
            b.extend_from_slice(&(p.added.len() as u32).to_le_bytes());
            for k in &p.added {
                b.extend_from_slice(&k.ino.to_le_bytes());
                b.extend_from_slice(&k.tag.to_le_bytes());
                b.push(k.ftype);
                b.push(k.name.len() as u8);
                b.extend_from_slice(&k.name);
            }
        }
        b
    }
    fn decode(b: &[u8]) -> Option<Delta> {
        let mut p = 0usize;
        let take = |p: &mut usize, n: usize| -> Option<&[u8]> {
            let s = b.get(*p..*p + n)?;
            *p += n;
            Some(s)
        };
        let u32_ = |p: &mut usize| -> Option<u32> { Some(u32::from_le_bytes(take(p, 4)?.try_into().ok()?)) };
        let i64_ = |p: &mut usize| -> Option<i64> { Some(i64::from_le_bytes(take(p, 8)?.try_into().ok()?)) };
        let st = State::decode(take(&mut p, State::SIZE)?);
        let nr = u32_(&mut p)? as usize;
        let mut removed = Vec::with_capacity(nr.min(1 << 20));
        for _ in 0..nr {
            removed.push(u32_(&mut p)?);
        }
        let nd = u32_(&mut p)? as usize;
        let mut dirs = Vec::with_capacity(nd.min(1 << 20));
        for _ in 0..nd {
            let meta = Meta { ino: u32_(&mut p)?, gen: u32_(&mut p)?, mtime: i64_(&mut p)?, ctime: i64_(&mut p)? };
            let nk = u32_(&mut p)? as usize;
            let mut kids = Vec::with_capacity(nk.min(1 << 20));
            for _ in 0..nk {
                let ino = u32_(&mut p)?;
                let tag = u32_(&mut p)?;
                let h = take(&mut p, 2)?;
                let (ftype, nl) = (h[0], h[1] as usize);
                kids.push(Kid { ino, ftype, tag, name: take(&mut p, nl)?.into() });
            }
            dirs.push(OvDir { meta, kids });
        }
        let np = u32_(&mut p)? as usize;
        let mut patches = Vec::with_capacity(np.min(1 << 20));
        for _ in 0..np {
            let meta = Meta { ino: u32_(&mut p)?, gen: u32_(&mut p)?, mtime: i64_(&mut p)?, ctime: i64_(&mut p)? };
            let nr = u32_(&mut p)? as usize;
            let mut gone = Vec::with_capacity(nr.min(1 << 20));
            for _ in 0..nr {
                let nl = take(&mut p, 1)?[0] as usize;
                gone.push(take(&mut p, nl)?.into());
            }
            let na = u32_(&mut p)? as usize;
            let mut added = Vec::with_capacity(na.min(1 << 20));
            for _ in 0..na {
                let ino = u32_(&mut p)?;
                let tag = u32_(&mut p)?;
                let h = take(&mut p, 2)?;
                let (ftype, nl) = (h[0], h[1] as usize);
                added.push(Kid { ino, ftype, tag, name: take(&mut p, nl)?.into() });
            }
            patches.push(DirPatch { meta, removed: gone, added });
        }
        (p == b.len()).then_some(Delta { st, removed, dirs, patches })
    }
}

// ---- base --------------------------------------------------------------------------

/// The base layout as owned arrays (built, or compacted, before being written).
#[derive(Default)]
pub struct Arrays {
    pub dirs: Vec<DirRec>,
    pub ino: Vec<u32>,
    pub ftype: Vec<u8>,
    pub nlen: Vec<u8>,
    pub noff: Vec<u32>,
    pub names: Vec<u8>,
    /// Per entry: see [`Kid::tag`].
    pub tag: Vec<u32>,
}

enum Store {
    Owned(Arrays),
    Mapped { map: memmap2::Mmap, sec: [(usize, usize); 7] },
}

pub struct Base {
    store: Store,
    pub uuid: [u8; 16],
    pub gen: u64,
    pub st: State,
}

/// # Safety
/// `sec` was bounds- and alignment-checked against the map in [`Base::open`].
unsafe fn view<T>(map: &memmap2::Mmap, sec: (usize, usize)) -> &[T] {
    std::slice::from_raw_parts(map.as_ptr().add(sec.0) as *const T, sec.1)
}

macro_rules! accessor {
    ($name:ident, $t:ty, $i:expr) => {
        #[inline]
        pub fn $name(&self) -> &[$t] {
            match &self.store {
                Store::Owned(a) => &a.$name,
                // SAFETY: see `view`.
                Store::Mapped { map, sec } => unsafe { view(map, sec[$i]) },
            }
        }
    };
}

impl Base {
    accessor!(dirs, DirRec, 0);
    accessor!(ino, u32, 1);
    accessor!(noff, u32, 2);
    accessor!(nlen, u8, 3);
    accessor!(ftype, u8, 4);
    accessor!(names, u8, 5);
    accessor!(tag, u32, 6);

    pub fn owned(a: Arrays, uuid: [u8; 16], gen: u64, st: State) -> Base {
        Base { store: Store::Owned(a), uuid, gen, st }
    }

    #[inline]
    pub fn name(&self, e: usize) -> &[u8] {
        let (noff, nlen) = (self.noff(), self.nlen());
        match (noff.get(e), nlen.get(e)) {
            (Some(&o), Some(&l)) => self.names().get(o as usize..o as usize + l as usize).unwrap_or(&[]),
            _ => &[],
        }
    }
    pub fn dir_idx(&self, ino: u32) -> Option<usize> {
        self.dirs().binary_search_by_key(&ino, |d| d.ino).ok()
    }
    pub fn children(&self, d: usize) -> std::ops::Range<usize> {
        let r = &self.dirs()[d];
        let n = self.ino().len();
        (r.first as usize).min(n)..((r.first as u64 + r.count as u64) as usize).min(n)
    }
    pub fn mapped_bytes(&self) -> usize {
        match &self.store {
            Store::Mapped { map, .. } => map.len(),
            Store::Owned(_) => 0,
        }
    }

    /// Writes a base file atomically (temp file + rename).
    pub fn write(path: &Path, a: &Arrays, uuid: [u8; 16], gen: u64, st: &State) -> std::io::Result<()> {
        let tmp = path.with_extension("db.tmp");
        let f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
        let sections: [&[u8]; 7] = [
            as_bytes(&a.dirs),
            as_bytes(&a.ino),
            as_bytes(&a.noff),
            &a.nlen,
            &a.ftype,
            &a.names,
            as_bytes(&a.tag),
        ];
        let counts = [a.dirs.len(), a.ino.len(), a.noff.len(), a.nlen.len(), a.ftype.len(), a.names.len(), a.tag.len()];
        let mut hdr = vec![0u8; PAGE];
        hdr[0..8].copy_from_slice(BASE_MAGIC);
        hdr[8..24].copy_from_slice(&uuid);
        hdr[24..32].copy_from_slice(&gen.to_le_bytes());
        hdr[64..128].copy_from_slice(&st.encode());
        let mut off = PAGE;
        for (i, s) in sections.iter().enumerate() {
            let at = 128 + i * 16;
            hdr[at..at + 8].copy_from_slice(&(off as u64).to_le_bytes());
            hdr[at + 8..at + 16].copy_from_slice(&(counts[i] as u64).to_le_bytes());
            off += s.len().div_ceil(PAGE) * PAGE;
        }
        let csum = crc32c(!0, &hdr[..PAGE - 4]);
        hdr[PAGE - 4..].copy_from_slice(&csum.to_le_bytes());
        w.write_all(&hdr)?;
        let zeros = vec![0u8; PAGE];
        for s in sections {
            w.write_all(s)?;
            let pad = s.len().div_ceil(PAGE) * PAGE - s.len();
            w.write_all(&zeros[..pad])?;
        }
        w.flush()?;
        drop(w);
        std::fs::rename(&tmp, path)
    }

    /// Maps a base file. Validates the header and section bounds only (O(1)); all array
    /// accesses are bounds-checked, so a damaged file gives wrong answers, never UB.
    pub fn open(path: &Path) -> std::io::Result<Base> {
        let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_string());
        let f = std::fs::File::open(path)?;
        // SAFETY: the file is only replaced by rename, never modified in place.
        let map = unsafe { memmap2::Mmap::map(&f)? };
        if map.len() < PAGE || &map[0..8] != BASE_MAGIC {
            return Err(bad("bad magic"));
        }
        if crc32c(!0, &map[..PAGE - 4]) != u32::from_le_bytes(map[PAGE - 4..PAGE].try_into().unwrap()) {
            return Err(bad("bad header checksum"));
        }
        let uuid: [u8; 16] = map[8..24].try_into().unwrap();
        let gen = u64::from_le_bytes(map[24..32].try_into().unwrap());
        let st = State::decode(&map[64..128]);
        let sizes = [std::mem::size_of::<DirRec>(), 4, 4, 1, 1, 1, 4];
        let mut sec = [(0usize, 0usize); 7];
        for i in 0..7 {
            let at = 128 + i * 16;
            let off = u64::from_le_bytes(map[at..at + 8].try_into().unwrap()) as usize;
            let n = u64::from_le_bytes(map[at + 8..at + 16].try_into().unwrap()) as usize;
            let end = n.checked_mul(sizes[i]).and_then(|b| b.checked_add(off));
            if off % PAGE != 0 || end.is_none_or(|e| e > map.len()) {
                return Err(bad("section out of bounds"));
            }
            sec[i] = (off, n);
        }
        if sec[1].1 != sec[2].1 || sec[1].1 != sec[3].1 || sec[1].1 != sec[4].1 || sec[1].1 != sec[6].1 {
            return Err(bad("entry arrays differ in length"));
        }
        let _ = map.advise(memmap2::Advice::WillNeed);
        Ok(Base { store: Store::Mapped { map, sec }, uuid, gen, st })
    }
}

fn as_bytes<T: Copy>(v: &[T]) -> &[u8] {
    // SAFETY: T is plain old data (u32 / DirRec, which has no padding) on a little-endian host.
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) }
}

// ---- log -----------------------------------------------------------------------------

pub fn new_log(path: &Path, gen: u64) -> std::io::Result<()> {
    let tmp = path.with_extension("log.tmp");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    let mut h = [0u8; 32];
    h[..8].copy_from_slice(LOG_MAGIC);
    h[8..16].copy_from_slice(&gen.to_le_bytes());
    f.write_all(&h)?;
    drop(f);
    std::fs::rename(&tmp, path)
}

/// Appends one record (a single `write` on an O_APPEND fd).
pub fn append_log(path: &Path, gen: u64, payload: &[u8]) -> std::io::Result<u64> {
    let mut hdr = [0u8; 32];
    {
        use std::io::Read;
        let mut f = std::fs::File::open(path)?;
        f.read_exact(&mut hdr)?;
    }
    if &hdr[..8] != LOG_MAGIC || u64::from_le_bytes(hdr[8..16].try_into().unwrap()) != gen {
        return Err(std::io::Error::other("log belongs to another base"));
    }
    let mut rec = Vec::with_capacity(payload.len() + 8);
    rec.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    rec.extend_from_slice(&crc32c(!0, payload).to_le_bytes());
    rec.extend_from_slice(payload);
    let mut f = std::fs::OpenOptions::new().append(true).open(path)?;
    f.write_all(&rec)?;
    Ok(f.metadata()?.len())
}

/// Reads every intact record of the log that belongs to base generation `gen`.
pub fn read_log(path: &Path, gen: u64) -> (Vec<Delta>, u64) {
    let Ok(b) = std::fs::read(path) else { return (Vec::new(), 0) };
    if b.len() < 32 || &b[..8] != LOG_MAGIC || u64::from_le_bytes(b[8..16].try_into().unwrap()) != gen {
        return (Vec::new(), 0);
    }
    let mut out = Vec::new();
    let mut p = 32usize;
    while p + 8 <= b.len() {
        let n = u32::from_le_bytes(b[p..p + 4].try_into().unwrap()) as usize;
        let c = u32::from_le_bytes(b[p + 4..p + 8].try_into().unwrap());
        let Some(payload) = b.get(p + 8..p + 8 + n) else { break };
        if crc32c(!0, payload) != c {
            break;
        }
        match Delta::decode(payload) {
            Some(d) => out.push(d),
            None => break,
        }
        p += 8 + n;
    }
    (out, b.len() as u64)
}

pub fn new_gen() -> u64 {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    t ^ ((std::process::id() as u64) << 40) ^ 0x9E37_79B9_7F4A_7C15
}

pub struct DbFiles {
    pub base: PathBuf,
    pub log: PathBuf,
    pub lock: PathBuf,
}

impl DbFiles {
    pub fn new(dir: &Path, uuid: &str) -> DbFiles {
        DbFiles {
            base: dir.join(format!("{uuid}.db")),
            log: dir.join(format!("{uuid}.log")),
            lock: dir.join(format!("{uuid}.lock")),
        }
    }
}

// ---- assembling a base ------------------------------------------------------------

pub enum Kids<'a> {
    Base(&'a Base, usize),
    Ov(&'a [Kid]),
    Read(&'a DirRead, usize),
    Empty,
}

fn for_each_kid(k: &Kids, f: &mut dyn FnMut(u32, u8, &[u8], u32)) {
    match *k {
        Kids::Base(b, d) => {
            let (ino, t, tag) = (b.ino(), b.ftype(), b.tag());
            for e in b.children(d) {
                f(ino[e], t[e], b.name(e), tag[e]);
            }
        }
        Kids::Ov(v) => {
            for k in v {
                f(k.ino, k.ftype, &k.name, k.tag);
            }
        }
        Kids::Read(dr, i) => {
            for e in dr.start[i] as usize..dr.start[i + 1] as usize {
                f(dr.ino[e], dr.ftype[e], dr.name(e), dr.tag[e]);
            }
        }
        Kids::Empty => {}
    }
}

/// Lays out base arrays from per-directory metadata and children, keeping only
/// directories reachable from the root, with parent links filled in.
pub fn assemble(mut items: Vec<(Meta, Kids)>) -> Arrays {
    items.sort_unstable_by_key(|x| x.0.ino);
    items.dedup_by_key(|x| x.0.ino);
    let n = items.len();
    let find = |ino: u32| items.binary_search_by_key(&ino, |x| x.0.ino).ok();
    let mut reach = vec![false; n];
    let mut stack: Vec<usize> = find(ROOT_INO).into_iter().collect();
    if let Some(&r) = stack.first() {
        reach[r] = true;
    }
    while let Some(i) = stack.pop() {
        for_each_kid(&items[i].1, &mut |ino, t, _, _| {
            if t == ft::DIR || t == ft::UNKNOWN {
                if let Some(j) = find(ino) {
                    if !reach[j] {
                        reach[j] = true;
                        stack.push(j);
                    }
                }
            }
        });
    }
    let (mut total, mut name_bytes) = (0usize, 0usize);
    for (i, it) in items.iter().enumerate() {
        if reach[i] {
            for_each_kid(&it.1, &mut |_, _, nm, _| {
                total += 1;
                name_bytes += nm.len();
            });
        }
    }
    let mut a = Arrays::default();
    a.ino.reserve_exact(total);
    a.ftype.reserve_exact(total);
    a.nlen.reserve_exact(total);
    a.noff.reserve_exact(total);
    a.tag.reserve_exact(total);
    a.names.reserve_exact(name_bytes);
    for (i, it) in items.iter().enumerate() {
        if !reach[i] {
            continue;
        }
        let first = a.ino.len() as u32;
        for_each_kid(&it.1, &mut |ino, t, nm, tag| {
            a.ino.push(ino);
            a.tag.push(tag);
            a.ftype.push(t);
            a.nlen.push(nm.len() as u8);
            a.noff.push(a.names.len() as u32);
            a.names.extend_from_slice(nm);
        });
        let m = it.0;
        a.dirs.push(DirRec {
            ino: m.ino,
            parent: NONE,
            name_ent: NONE,
            first,
            count: a.ino.len() as u32 - first,
            gen: m.gen,
            mtime: m.mtime,
            ctime: m.ctime,
        });
    }
    for d in 0..a.dirs.len() {
        let r = a.dirs[d];
        for e in r.first as usize..(r.first + r.count) as usize {
            let t = a.ftype[e];
            if t != ft::DIR && t != ft::UNKNOWN {
                continue;
            }
            if let Ok(c) = a.dirs.binary_search_by_key(&a.ino[e], |x| x.ino) {
                if a.dirs[c].parent == NONE && a.dirs[c].ino != ROOT_INO {
                    a.dirs[c].parent = r.ino;
                    a.dirs[c].name_ent = e as u32;
                }
            }
        }
    }
    a
}

// ---- snapshot: base + overlay --------------------------------------------------------

#[derive(Default)]
pub(crate) struct Overlay {
    pub(crate) dirs: HashMap<u32, OvDir>,
    removed: HashSet<u32>,
    /// Effective parent of a directory listed by an overlay dir: (parent ino, kid index).
    parent: HashMap<u32, (u32, u32)>,
    /// Base dir indices superseded by the overlay (changed or removed).
    masked: Vec<bool>,
}

/// A directory handle: a base directory index, or an overlay directory inode.
#[derive(Clone, Copy, Debug)]
pub enum D {
    B(usize),
    O(u32),
}

#[derive(Debug, Default, Clone)]
pub struct Report {
    pub mode: String,
    pub txns: u32,
    pub logged_blocks: usize,
    pub dirs_reread: usize,
    pub dirs_removed: usize,
    pub fallback_dirs: usize,
    /// Directories updated entry by entry, from only the blocks (or index ranges) of
    /// them that changed, and how many such pieces were read.
    pub dirs_patched: usize,
    pub pieces_read: usize,
    pub elapsed: Duration,
}

/// One directory entry that appeared or disappeared.
#[derive(Clone, Debug)]
pub struct EntryChange {
    /// The directory it is (or was) listed in.
    pub dir: u32,
    pub name: Box<[u8]>,
    pub ino: u32,
    pub ftype: u8,
}

#[derive(Default, Debug)]
pub struct EntryChanges {
    pub added: Vec<EntryChange>,
    pub removed: Vec<EntryChange>,
}

/// Tag of an entry whose position in its directory isn't known (it was listed through
/// the mount). A directory with such entries is always re-read whole.
pub const TAG_UNKNOWN: u32 = u32::MAX;

/// Lists a directory through the mounted filesystem (getdents), by internal path.
pub type Fallback<'a> = &'a (dyn Fn(&[u8]) -> Option<Vec<Kid>> + Sync);

pub(crate) fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub struct Snapshot {
    pub base: Base,
    pub(crate) ov: Overlay,
    pub st: State,
    pub log_bytes: u64,
    pub log_records: usize,
}

impl Snapshot {
    pub fn new(base: Base) -> Snapshot {
        let st = base.st;
        let n = base.dirs().len();
        Snapshot { base, ov: Overlay { masked: vec![false; n], ..Default::default() }, st, log_bytes: 0, log_records: 0 }
    }

    /// Maps the base and replays its change log.
    pub fn open(files: &DbFiles, uuid: &[u8; 16]) -> Option<Snapshot> {
        let base = Base::open(&files.base).ok().filter(|b| &b.uuid == uuid)?;
        let gen = base.gen;
        let mut s = Snapshot::new(base);
        let (deltas, bytes) = read_log(&files.log, gen);
        s.log_bytes = bytes;
        s.log_records = deltas.len();
        s.replay(deltas);
        Some(s)
    }

    /// The base arrays, if they are in memory and nothing overlays them.
    pub fn owned_arrays(&self) -> Option<&Arrays> {
        match &self.base.store {
            Store::Owned(a) if self.overlay_dirs() == 0 => Some(a),
            _ => None,
        }
    }

    pub fn overlay_dirs(&self) -> usize {
        self.ov.dirs.len() + self.ov.removed.len()
    }
    pub fn dir_count(&self) -> usize {
        self.ov.masked.iter().filter(|m| !**m).count() + self.ov.dirs.len()
    }
    pub fn entry_count(&self) -> usize {
        let masked: usize = (0..self.base.dirs().len())
            .filter(|&i| self.ov.masked[i])
            .map(|i| self.base.children(i).len())
            .sum();
        self.base.ino().len() - masked + self.ov.dirs.values().map(|d| d.kids.len()).sum::<usize>()
    }

    /// The directory `p` describes, rebuilt from what the index holds now.
    fn patched(&self, p: DirPatch) -> OvDir {
        // An added name replaces any entry of that name, so a patch can never leave two.
        let gone: HashSet<&[u8]> = p.removed.iter().map(|n| &**n).chain(p.added.iter().map(|k| &*k.name)).collect();
        let mut kids = Vec::new();
        if let Some(d) = self.dir(p.meta.ino) {
            self.for_kids_tagged(d, |ino, ftype, name, tag| {
                if !gone.contains(name) {
                    kids.push(Kid { ino, ftype, tag, name: name.into() });
                }
            });
        }
        kids.extend(p.added);
        OvDir { meta: p.meta, kids }
    }

    /// The difference between a directory's new contents and what the index holds, if
    /// that is much smaller than the contents.
    fn diff(&self, od: &OvDir) -> Option<DirPatch> {
        if od.kids.len() < 32 {
            return None;
        }
        let d = self.dir(od.meta.ino)?;
        let new: HashMap<&[u8], (u32, u8, u32)> = od.kids.iter().map(|k| (&*k.name, (k.ino, k.ftype, k.tag))).collect();
        let mut removed: Vec<Box<[u8]>> = Vec::new();
        let mut kept: HashSet<&[u8]> = HashSet::new();
        self.for_kids_tagged(d, |ino, ftype, name, tag| {
            if new.get(name) == Some(&(ino, ftype, tag)) {
                kept.insert(name);
            } else {
                removed.push(name.into());
            }
        });
        let added: Vec<Kid> = od.kids.iter().filter(|k| !kept.contains(&*k.name)).cloned().collect();
        ((removed.len() + added.len()) * 4 < od.kids.len()).then_some(DirPatch { meta: od.meta, removed, added })
    }

    pub fn apply(&mut self, d: Delta) {
        self.apply_raw(d);
        self.finish();
    }

    /// Applies a change without refreshing the lookup tables: call [`Self::finish`]
    /// before using the snapshot.
    fn apply_raw(&mut self, mut d: Delta) {
        let patches = std::mem::take(&mut d.patches);
        for p in patches {
            // Already in the overlay (a big directory that keeps changing): edit it in
            // place instead of rebuilding the whole listing.
            if let Some(od) = self.ov.dirs.get_mut(&p.meta.ino) {
                if !p.removed.is_empty() || !p.added.is_empty() {
                    let gone: HashSet<&[u8]> = p.removed.iter().map(|n| &**n).chain(p.added.iter().map(|k| &*k.name)).collect();
                    od.kids.retain(|k| !gone.contains(&*k.name));
                }
                od.kids.extend(p.added);
                od.meta = p.meta;
            } else {
                let od = self.patched(p);
                d.dirs.push(od);
            }
        }
        for r in &d.removed {
            self.ov.dirs.remove(r);
            self.ov.removed.insert(*r);
        }
        for od in d.dirs {
            self.ov.removed.remove(&od.meta.ino);
            self.ov.dirs.insert(od.meta.ino, od);
        }
        self.st = d.st;
    }

    /// Rebuilds the overlay's lookup tables (parents of listed directories, and which
    /// base directories are superseded).
    fn finish(&mut self) {
        self.ov.parent.clear();
        for (&p, od) in &self.ov.dirs {
            for (k, kid) in od.kids.iter().enumerate() {
                if kid.ftype == ft::DIR || kid.ftype == ft::UNKNOWN {
                    self.ov.parent.entry(kid.ino).or_insert((p, k as u32));
                }
            }
        }
        self.ov.masked.iter_mut().for_each(|m| *m = false);
        for ino in self.ov.dirs.keys().chain(self.ov.removed.iter()) {
            if let Some(i) = self.base.dir_idx(*ino) {
                self.ov.masked[i] = true;
            }
        }
    }

    /// Replays a whole log. Differences recorded for the same directory are merged
    /// first, so a directory that changed in a thousand records is rebuilt once.
    fn replay(&mut self, deltas: Vec<Delta>) {
        struct Pending {
            meta: Meta,
            removed: HashSet<Box<[u8]>>,
            added: HashMap<Box<[u8]>, Kid>,
        }
        let mut pending: HashMap<u32, Pending> = HashMap::new();
        fn flush(s: &mut Snapshot, st: State, p: Pending) {
            let patch = DirPatch { meta: p.meta, removed: p.removed.into_iter().collect(), added: p.added.into_values().collect() };
            s.apply_raw(Delta { st, patches: vec![patch], ..Default::default() });
        }
        for mut d in deltas {
            // A full listing or a removal replaces whatever was pending for that directory.
            for ino in d.removed.iter().copied().chain(d.dirs.iter().map(|o| o.meta.ino)) {
                pending.remove(&ino);
            }
            for q in std::mem::take(&mut d.patches) {
                let p = pending.entry(q.meta.ino).or_insert_with(|| Pending { meta: q.meta, removed: HashSet::new(), added: HashMap::new() });
                p.meta = q.meta;
                for name in q.removed {
                    // Gone again after an earlier record added it, and gone from whatever
                    // the snapshot lists (removing a name that isn't there does nothing).
                    p.added.remove(&name);
                    p.removed.insert(name);
                }
                for k in q.added {
                    p.added.insert(k.name.clone(), k);
                }
            }
            self.apply_raw(d);
        }
        let st = self.st;
        for (_, p) in pending {
            flush(self, st, p);
        }
        self.finish();
    }

    pub fn dir(&self, ino: u32) -> Option<D> {
        if self.ov.dirs.contains_key(&ino) {
            return Some(D::O(ino));
        }
        if self.ov.removed.contains(&ino) {
            return None;
        }
        self.base.dir_idx(ino).map(D::B)
    }

    pub fn ino_of(&self, d: D) -> u32 {
        match d {
            D::B(i) => self.base.dirs()[i].ino,
            D::O(ino) => ino,
        }
    }

    pub fn meta(&self, ino: u32) -> Option<Meta> {
        match self.dir(ino)? {
            D::O(i) => Some(self.ov.dirs[&i].meta),
            D::B(i) => {
                let r = self.base.dirs()[i];
                Some(Meta { ino: r.ino, gen: r.gen, mtime: r.mtime, ctime: r.ctime })
            }
        }
    }

    #[inline]
    pub fn for_kids<'s>(&'s self, d: D, mut f: impl FnMut(u32, u8, &'s [u8])) {
        match d {
            D::B(i) => {
                let (ino, t) = (self.base.ino(), self.base.ftype());
                for e in self.base.children(i) {
                    f(ino[e], t[e], self.base.name(e));
                }
            }
            D::O(o) => {
                if let Some(od) = self.ov.dirs.get(&o) {
                    for k in &od.kids {
                        f(k.ino, k.ftype, &k.name);
                    }
                }
            }
        }
    }

    /// Like [`Self::for_kids`], with each entry's tag (see [`Kid::tag`]).
    pub fn for_kids_tagged<'s>(&'s self, d: D, mut f: impl FnMut(u32, u8, &'s [u8], u32)) {
        match d {
            D::B(i) => {
                let (ino, t, tag) = (self.base.ino(), self.base.ftype(), self.base.tag());
                for e in self.base.children(i) {
                    f(ino[e], t[e], self.base.name(e), tag.get(e).copied().unwrap_or(0));
                }
            }
            D::O(o) => {
                if let Some(od) = self.ov.dirs.get(&o) {
                    for k in &od.kids {
                        f(k.ino, k.ftype, &k.name, k.tag);
                    }
                }
            }
        }
    }

    /// The directory that currently lists `ino`, and the name it lists it under.
    pub fn parent(&self, ino: u32) -> Option<(u32, &[u8])> {
        if ino == ROOT_INO {
            return None;
        }
        if let Some(&(p, k)) = self.ov.parent.get(&ino) {
            return Some((p, &self.ov.dirs.get(&p)?.kids.get(k as usize)?.name));
        }
        let i = self.base.dir_idx(ino)?;
        let r = self.base.dirs()[i];
        if r.parent == NONE || r.name_ent == NONE {
            return None;
        }
        let pi = self.base.dir_idx(r.parent)?;
        // A superseded parent that no longer lists us would have put us in `ov.parent`.
        if self.ov.masked[pi] {
            return None;
        }
        Some((r.parent, self.base.name(r.name_ent as usize)))
    }

    pub fn resolve(&self, rel: &Path) -> Option<u32> {
        self.resolve_from(ROOT_INO, rel)
    }

    /// Follows `rel` down from directory `start`.
    pub fn resolve_from(&self, start: u32, rel: &Path) -> Option<u32> {
        use std::os::unix::ffi::OsStrExt;
        use std::path::Component::*;
        let mut cur = start;
        self.dir(cur)?;
        for comp in rel.components() {
            match comp {
                RootDir | CurDir => {}
                ParentDir => cur = self.parent(cur).map_or(cur, |p| p.0),
                Normal(n) => {
                    let nb = n.as_bytes();
                    let mut found = None;
                    self.for_kids(self.dir(cur)?, |ino, t, name| {
                        if found.is_none() && name == nb && (t == ft::DIR || t == ft::UNKNOWN) {
                            found = Some(ino);
                        }
                    });
                    cur = found?;
                    self.dir(cur)?;
                }
                Prefix(_) => return None,
            }
        }
        Some(cur)
    }

    /// Path from the filesystem root without a leading slash ("" for the root).
    pub fn internal_path(&self, mut ino: u32) -> Option<Vec<u8>> {
        let mut parts: Vec<&[u8]> = Vec::new();
        for _ in 0..4096 {
            if ino == ROOT_INO {
                let mut out = Vec::new();
                for (i, p) in parts.iter().rev().enumerate() {
                    if i > 0 {
                        out.push(b'/');
                    }
                    out.extend_from_slice(p);
                }
                return Some(out);
            }
            let (p, name) = self.parent(ino)?;
            parts.push(name);
            ino = p;
        }
        None
    }

    /// Known directories with an inode number in `[lo, hi)`.
    pub(crate) fn dirs_in_range(&self, lo: u64, hi: u64) -> Vec<u32> {
        let d = self.base.dirs();
        let a = d.partition_point(|r| (r.ino as u64) < lo);
        let b = d.partition_point(|r| (r.ino as u64) < hi);
        let mut v: Vec<u32> = (a..b).filter(|&i| !self.ov.masked[i]).map(|i| d[i].ino).collect();
        v.extend(self.ov.dirs.keys().filter(|&&i| (i as u64) >= lo && (i as u64) < hi));
        v
    }

    /// Folds the overlay into fresh base arrays.
    pub fn compact(&self) -> Arrays {
        let mut items: Vec<(Meta, Kids)> = Vec::with_capacity(self.base.dirs().len() + self.ov.dirs.len());
        for (i, r) in self.base.dirs().iter().enumerate() {
            if !self.ov.masked[i] {
                items.push((Meta { ino: r.ino, gen: r.gen, mtime: r.mtime, ctime: r.ctime }, Kids::Base(&self.base, i)));
            }
        }
        for od in self.ov.dirs.values() {
            items.push((od.meta, Kids::Ov(&od.kids)));
        }
        assemble(items)
    }

    // ---- building and catching up ----------------------------------------------------

    /// Full scan: journal head first, then every directory inode and directory block.
    pub fn build(fs: &Fs, threads: usize, fallback: Fallback) -> ext4::Result<(Snapshot, Report)> {
        let t = Instant::now();
        let started = now_secs();
        let cursor = Journal::open(fs).ok().flatten().and_then(|j| j.head(fs).ok());
        let st = State::capture(fs, cursor, started);
        let (dirs, _) = par::scan_dir_inodes(fs, true, threads)?;
        let dr = par::read_dirs(fs, &dirs, true, threads)?;
        let bad: HashSet<usize> = dr.bad.iter().copied().collect();
        let items: Vec<(Meta, Kids)> = dirs
            .iter()
            .enumerate()
            .map(|(i, d)| (Meta::of(d), if bad.contains(&i) { Kids::Empty } else { Kids::Read(&dr, i) }))
            .collect();
        let base = Base::owned(assemble(items), fs.sb.uuid, new_gen(), st);
        let mut snap = Snapshot::new(base);
        // Directories the raw reader couldn't trust: list them through the mount instead.
        let mut fix = Delta { st, ..Default::default() };
        for &i in &dr.bad {
            let ino = dirs[i].inode.ino;
            if let Some(kids) = snap.internal_path(ino).and_then(|p| fallback(&p)) {
                fix.dirs.push(OvDir { meta: Meta::of(&dirs[i]), kids });
            }
        }
        let nfix = fix.dirs.len();
        if !fix.is_empty() {
            snap.apply(fix);
            let a = snap.compact();
            snap = Snapshot::new(Base::owned(a, fs.sb.uuid, new_gen(), st));
        }
        let rep = Report {
            mode: "full build".into(),
            dirs_reread: dirs.len(),
            fallback_dirs: nfix,
            elapsed: t.elapsed(),
            ..Default::default()
        };
        Ok((snap, rep))
    }

    /// True if a directory must be re-read: new, different metadata, or modified so close
    /// to the last capture that a same-tick change could hide behind equal timestamps.
    fn dir_changed(&self, d: &DirInode) -> bool {
        let Some(m) = self.meta(d.inode.ino) else { return true };
        let margin = (self.st.updated_at - 2) * 1_000_000_000;
        m != Meta::of(d) || m.ctime >= margin || m.mtime >= margin
    }

    /// Decides whether the saved journal cursor still describes this filesystem.
    fn cursor_trust(&self, fs: &Fs, live: bool) -> Result<&'static str, &'static str> {
        let sb = &fs.sb;
        let s = &self.st;
        if !s.jvalid {
            return Err("no journal cursor");
        }
        if sb.blocks_count != s.blocks_count || sb.inodes_count != s.inodes_count {
            return Err("filesystem resized");
        }
        let same_mount = sb.mtime == s.s_mtime && sb.mnt_count as u32 == s.s_mnt_count;
        if same_mount && (live || (sb.wtime == s.s_wtime && sb.kbytes_written == s.kbytes_written)) {
            return Ok("journal");
        }
        // Mounted again since (e.g. a reboot) without an fsck in between: every kernel
        // mount journals its changes, so the cursor still holds if the log continues.
        if live && sb.lastcheck == s.s_lastcheck && sb.mnt_count as u32 > s.s_mnt_count {
            return Ok("journal (across remount)");
        }
        Err(if live { "fsck or offline changes since last run" } else { "image modified offline" })
    }

    /// Catches up with the filesystem. Returns the change record to persist (if any).
    pub fn catch_up(
        &self,
        fs: &mut Fs,
        live: bool,
        threads: usize,
        fallback: Fallback,
    ) -> ext4::Result<(Report, Option<Delta>)> {
        let t = Instant::now();
        let started = now_secs();
        let journal = Journal::open(fs).ok().flatten();
        let mut rep = Report::default();
        let trust = self.cursor_trust(fs, live);
        if let (Ok(label), Some(j)) = (trust, journal.as_ref()) {
            match j.walk(fs, Cursor { pos: self.st.jpos, seq: self.st.jseq })? {
                Walk::Unchanged(c) => {
                    rep.mode = format!("{label}: no new transactions");
                    rep.elapsed = t.elapsed();
                    let st = State { jpos: c.pos, jseq: c.seq, ..State::capture(fs, Some(c), self.st.updated_at) };
                    let changed = st != self.st;
                    return Ok((rep, changed.then(|| Delta { st, ..Default::default() })));
                }
                Walk::Changed { end, txns, blocks } => {
                    rep.mode = label.to_string();
                    rep.txns = txns;
                    rep.logged_blocks = blocks.len();
                    let slots = par::read_inode_blocks(fs, &blocks, true)?;
                    let mut reread = Vec::new();
                    let mut removed = Vec::new();
                    for (ino, d) in slots {
                        match d {
                            Some(d) if d.inode.is_dir() => {
                                if self.dir_changed(&d) {
                                    reread.push(d);
                                }
                            }
                            _ => {
                                if self.dir(ino).is_some() {
                                    removed.push(ino);
                                }
                            }
                        }
                    }
                    if !removed.is_empty() {
                        // Confirm with a fully verified read before dropping a directory.
                        for (ino, d) in par::read_inodes(fs, &removed, true)? {
                            if let Some(d) = d.filter(|d| d.inode.is_dir()) {
                                removed.retain(|&r| r != ino);
                                if self.dir_changed(&d) {
                                    reread.push(d);
                                }
                            }
                        }
                    }
                    let st = State::capture(fs, Some(end), started);
                    // The journal names every block these transactions wrote. A changed
                    // directory is updated from just those of its blocks.
                    let logged: HashSet<u64> = blocks.iter().copied().collect();
                    let delta = self.read_changes(fs, reread, removed, st, threads, fallback, Some(&logged), &mut rep)?;
                    rep.elapsed = t.elapsed();
                    return Ok((rep, Some(delta)));
                }
                Walk::Gap => rep.mode = "sweep (journal lapped the cursor)".into(),
            }
        } else {
            rep.mode = format!("sweep ({})", trust.err().unwrap_or("no journal"));
        }
        let cursor = journal.as_ref().and_then(|j| j.head(fs).ok());
        // The sweep walks every group: it needs their current descriptors.
        fs.reload_groups()?;
        let (dirs, _) = par::scan_dir_inodes(fs, true, threads)?;
        let mut seen = HashSet::with_capacity(dirs.len());
        let mut reread = Vec::new();
        for d in dirs {
            seen.insert(d.inode.ino);
            if self.dir_changed(&d) {
                reread.push(d);
            }
        }
        let mut removed: Vec<u32> = Vec::new();
        for (i, r) in self.base.dirs().iter().enumerate() {
            if !self.ov.masked[i] && !seen.contains(&r.ino) {
                removed.push(r.ino);
            }
        }
        removed.extend(self.ov.dirs.keys().filter(|i| !seen.contains(i)));
        let st = State::capture(fs, cursor, started);
        let delta = self.read_changes(fs, reread, removed, st, threads, fallback, None, &mut rep)?;
        rep.elapsed = t.elapsed();
        Ok((rep, Some(delta)))
    }

    #[allow(clippy::too_many_arguments)]
    fn read_changes(
        &self,
        fs: &Fs,
        mut reread: Vec<DirInode>,
        removed: Vec<u32>,
        st: State,
        threads: usize,
        fallback: Fallback,
        logged: Option<&HashSet<u64>>,
        rep: &mut Report,
    ) -> ext4::Result<Delta> {
        let mut delta = Delta { st, removed, dirs: Vec::new(), patches: Vec::new() };
        rep.dirs_removed = delta.removed.len();
        let mut known: HashSet<u32> = reread.iter().map(|d| d.inode.ino).collect();
        if let Some(logged) = logged {
            // Entry-level path: for a directory the index already has, read only the
            // blocks of it that the journal logged, and replace the entries that lived
            // in those blocks. Whatever can't be done that way is re-read whole below.
            let next = AtomicUsize::new(0);
            type Done = (usize, ext4::Result<Option<(DirPatch, usize)>>);
            let done: std::sync::Mutex<Vec<Done>> = std::sync::Mutex::new(Vec::new());
            std::thread::scope(|s| {
                for _ in 0..threads.clamp(1, reread.len().max(1)) {
                    s.spawn(|| loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(d) = reread.get(i) else { break };
                        let r = (|| -> ext4::Result<Option<(DirPatch, usize)>> {
                            let Some(known_dir) = self.dir(d.inode.ino) else { return Ok(None) };
                            if !self.tags_known(known_dir) {
                                return Ok(None);
                            }
                            let Some(b) = par::read_dir_blocks(fs, d, true, logged)? else { return Ok(None) };
                            let read: HashSet<u32> = b.read.iter().copied().collect();
                            let now: Vec<Kid> = b.entries.into_iter().map(|(ino, ftype, tag, name)| Kid { ino, ftype, tag, name: name.into() }).collect();
                            // An entry is replaced if its block was read, or no longer exists.
                            let gone = |tag: u32| read.contains(&tag) || b.mapped.binary_search(&tag).is_err();
                            Ok(self.patch_pieces(Meta::of(d), gone, now).map(|p| (p, read.len())))
                        })();
                        done.lock().unwrap().push((i, r));
                    });
                }
            });
            let mut whole = vec![true; reread.len()];
            let mut fresh: Vec<u32> = Vec::new();
            for (i, r) in done.into_inner().unwrap() {
                if let Some((p, pieces)) = r? {
                    for k in &p.added {
                        if (k.ftype == ft::DIR || k.ftype == ft::UNKNOWN) && self.dir(k.ino).is_none() && known.insert(k.ino) {
                            fresh.push(k.ino);
                        }
                    }
                    rep.dirs_patched += 1;
                    rep.pieces_read += pieces;
                    delta.patches.push(p);
                    whole[i] = false;
                }
            }
            let mut i = 0;
            reread.retain(|_| {
                i += 1;
                whole[i - 1]
            });
            // New subdirectories named by those blocks: read them whole.
            if !fresh.is_empty() {
                reread.extend(par::read_inodes(fs, &fresh, true)?.into_iter().filter_map(|(_, d)| d.filter(|d| d.inode.is_dir())));
            }
        }
        while !reread.is_empty() {
            let dr = par::read_dirs(fs, &reread, true, threads)?;
            let bad: HashSet<usize> = dr.bad.iter().copied().collect();
            let mut fresh = Vec::new();
            for (i, d) in reread.iter().enumerate() {
                let mut meta = Meta::of(d);
                let kids: Vec<Kid> = if bad.contains(&i) {
                    rep.fallback_dirs += 1;
                    match self.internal_path(d.inode.ino).and_then(|p| fallback(&p)) {
                        Some(k) => k,
                        None => {
                            meta.mtime = 0; // force a retry next run
                            Vec::new()
                        }
                    }
                } else {
                    (dr.start[i] as usize..dr.start[i + 1] as usize)
                        .map(|e| Kid { ino: dr.ino[e], ftype: dr.ftype[e], tag: dr.tag[e], name: dr.name(e).into() })
                        .collect()
                };
                for k in &kids {
                    if (k.ftype == ft::DIR || k.ftype == ft::UNKNOWN) && self.dir(k.ino).is_none() && known.insert(k.ino) {
                        fresh.push(k.ino);
                    }
                }
                delta.dirs.push(OvDir { meta, kids });
            }
            rep.dirs_reread += reread.len();
            // Brand-new subdirectories (e.g. a tree moved or extracted in): read them too.
            reread = if fresh.is_empty() {
                Vec::new()
            } else {
                par::read_inodes(fs, &fresh, true)?.into_iter().filter_map(|(_, d)| d.filter(|d| d.inode.is_dir())).collect()
            };
        }
        Ok(delta)
    }

    /// True if every entry of directory `d` knows where in the directory it lives.
    pub fn tags_known(&self, d: D) -> bool {
        let mut ok = true;
        self.for_kids_tagged(d, |_, _, _, tag| ok &= tag != TAG_UNKNOWN);
        ok
    }

    /// The entry-level change to a directory, given the current contents (`now`) of the
    /// pieces of it that changed. `replaced(tag)` says whether an entry with that tag
    /// lived in one of those pieces: such an entry is gone unless `now` still has it.
    pub fn patch_pieces(&self, meta: Meta, replaced: impl Fn(u32) -> bool, now: Vec<Kid>) -> Option<DirPatch> {
        let d = self.dir(meta.ino)?;
        let new: HashMap<&[u8], (u32, u8, u32)> = now.iter().map(|k| (&*k.name, (k.ino, k.ftype, k.tag))).collect();
        let mut removed: Vec<Box<[u8]>> = Vec::new();
        let mut kept: HashSet<&[u8]> = HashSet::new();
        self.for_kids_tagged(d, |ino, ftype, name, tag| {
            if new.get(name) == Some(&(ino, ftype, tag)) {
                kept.insert(name);
            } else if replaced(tag) {
                removed.push(name.into());
            }
        });
        let added: Vec<Kid> = now.iter().filter(|k| !kept.contains(&*k.name)).cloned().collect();
        Some(DirPatch { meta, removed, added })
    }

    /// The individual entries a change adds and removes, relative to the current state.
    /// Call it *before* applying the change. An entry that only moved inside its
    /// directory (same name, inode and type) is not a change.
    pub fn entry_changes(&self, d: &Delta) -> EntryChanges {
        let mut out = EntryChanges::default();
        let mut one = |dir: u32, gone: Option<&HashSet<&[u8]>>, new: &[Kid]| {
            // What the directory has now, for the names involved.
            let names: HashSet<&[u8]> = new.iter().map(|k| &*k.name).collect();
            let mut old: HashMap<&[u8], (u32, u8)> = HashMap::new();
            if let Some(known) = self.dir(dir) {
                self.for_kids(known, |ino, t, name| {
                    // A full listing replaces everything; a patch only the names it mentions.
                    if gone.is_none_or(|g| g.contains(name)) || names.contains(name) {
                        old.insert(name, (ino, t));
                    }
                });
            }
            for k in new {
                if old.get(&*k.name) != Some(&(k.ino, k.ftype)) {
                    out.added.push(EntryChange { dir, name: k.name.clone(), ino: k.ino, ftype: k.ftype });
                }
            }
            let now: HashMap<&[u8], (u32, u8)> = new.iter().map(|k| (&*k.name, (k.ino, k.ftype))).collect();
            for (name, (ino, t)) in old {
                if now.get(name) != Some(&(ino, t)) {
                    out.removed.push(EntryChange { dir, name: name.into(), ino, ftype: t });
                }
            }
        };
        for od in &d.dirs {
            one(od.meta.ino, None, &od.kids);
        }
        for p in &d.patches {
            let gone: HashSet<&[u8]> = p.removed.iter().map(|n| &**n).collect();
            one(p.meta.ino, Some(&gone), &p.added);
        }
        // A directory that went away took its contents with it (unless it only moved:
        // then it shows up as an addition somewhere else). List what the index still
        // has under it, so `rm -r` reports every file, not just the top directory.
        let moved: HashSet<u32> = out.added.iter().filter(|c| c.ftype == ft::DIR).map(|c| c.ino).collect();
        let reread: HashSet<u32> = d.dirs.iter().map(|o| o.meta.ino).chain(d.patches.iter().map(|p| p.meta.ino)).collect();
        let mut queue: Vec<u32> = out.removed.iter().filter(|c| c.ftype == ft::DIR && !moved.contains(&c.ino)).map(|c| c.ino).collect();
        let mut seen: HashSet<u32> = HashSet::new();
        while let Some(dir) = queue.pop() {
            // Capped: a huge tree deleted at once shouldn't stall the feed.
            if out.removed.len() > 200_000 || reread.contains(&dir) || !seen.insert(dir) {
                continue;
            }
            let Some(known) = self.dir(dir) else { continue };
            self.for_kids(known, |ino, t, name| {
                if t == ft::DIR {
                    if moved.contains(&ino) {
                        return;
                    }
                    queue.push(ino);
                }
                out.removed.push(EntryChange { dir, name: name.into(), ino, ftype: t });
            });
        }
        out
    }

    /// Serializes a change for the log. Call it *before* applying the change: big
    /// directories that changed a little are stored as differences from the current state.
    pub fn encode_delta(&self, d: &Delta) -> Vec<u8> {
        let mut out = Delta { st: d.st, removed: d.removed.clone(), dirs: Vec::new(), patches: d.patches.clone() };
        for od in &d.dirs {
            match self.diff(od) {
                Some(p) => out.patches.push(p),
                None => out.dirs.push(od.clone()),
            }
        }
        out.encode()
    }

    // ---- search ------------------------------------------------------------------

    /// Whether the calling user could have discovered directory `ino` by listing their
    /// way down from `stop` (the search root): every directory on the way must be
    /// listable and searchable, and `ino` itself listable. Checking only `ino` would
    /// reveal names under a traverse-only (mode 711) parent.
    fn visible(
        &self,
        view: &View,
        stop: u32,
        ino: u32,
        memo: &mut HashMap<u32, Option<Rc<Vec<u8>>>>,
        access: &mut HashMap<u32, bool>,
    ) -> bool {
        let mut chain = Vec::new();
        let mut cur = ino;
        let mut ok = loop {
            if let Some(&v) = access.get(&cur) {
                break v;
            }
            chain.push(cur);
            if cur == stop || cur == view.root {
                break true;
            }
            match self.parent(cur) {
                Some((p, _)) if chain.len() < 4096 => cur = p,
                _ => break false,
            }
        };
        for &c in chain.iter().rev() {
            if ok {
                let mode = if c == ino { libc::R_OK } else { libc::R_OK | libc::X_OK };
                ok = view.dir_path(self, c, memo, 0).is_some_and(|p| can_access(&p, mode));
            }
            access.insert(c, ok);
        }
        ok
    }

    /// The path a directory has in `view` (None if it is hidden or unreachable there).
    pub fn path_in_view(&self, view: &View, ino: u32) -> Option<Vec<u8>> {
        view.dir_path(self, ino, &mut HashMap::new(), 0).map(|p| p.to_vec())
    }

    pub fn search(&self, view: &View, scope: Scope, pat: &Pattern, sink: &Sink, threads: usize) {
        let stop = match scope {
            Scope::All => view.root,
            Scope::Children(i) | Scope::Subtree(i) => i,
        };
        let list: Vec<D> = match scope {
            Scope::All => {
                let mut v: Vec<D> = (0..self.base.dirs().len()).filter(|&i| !self.ov.masked[i]).map(D::B).collect();
                v.extend(self.ov.dirs.keys().map(|&i| D::O(i)));
                v
            }
            Scope::Children(ino) => self.dir(ino).into_iter().collect(),
            Scope::Subtree(ino) => {
                let mut out: Vec<D> = self.dir(ino).into_iter().collect();
                let mut i = 0;
                while i < out.len() {
                    let cur = self.ino_of(out[i]);
                    i += 1;
                    let mut next = Vec::new();
                    self.for_kids(out[i - 1], |c, t, _| {
                        if (t == ft::DIR || t == ft::UNKNOWN) && !view.hidden.contains(&c) {
                            next.push(c);
                        }
                    });
                    for c in next {
                        if self.parent(c).map(|p| p.0) == Some(cur) {
                            if let Some(d) = self.dir(c) {
                                out.push(d);
                            }
                        }
                    }
                }
                out
            }
        };
        let chunk = 512usize;
        let next = AtomicUsize::new(0);
        let nchunks = list.len().div_ceil(chunk);
        std::thread::scope(|s| {
            for _ in 0..threads.max(1).min(nchunks.max(1)) {
                s.spawn(|| {
                    let mut batch = Batch::new(sink);
                    let mut memo: HashMap<u32, Option<Rc<Vec<u8>>>> = HashMap::new();
                    let mut access: HashMap<u32, bool> = HashMap::new();
                    let mut full = Vec::new();
                    loop {
                        let c = next.fetch_add(1, Ordering::Relaxed);
                        if c >= nchunks || batch.stopped() {
                            break;
                        }
                        for &d in &list[c * chunk..((c + 1) * chunk).min(list.len())] {
                            let dino = self.ino_of(d);
                            let mut dpath: Option<Option<Rc<Vec<u8>>>> = None;
                            let mut skip = false;
                            self.for_kids(d, |_, t, name| {
                                if skip || !sink.opts.type_ok(t) || !pat.match_name(name) {
                                    return;
                                }
                                let dp = dpath.get_or_insert_with(|| view.dir_path(self, dino, &mut memo, 0));
                                let Some(dp) = dp.clone() else {
                                    skip = true;
                                    return;
                                };
                                if view.check_access && !self.visible(view, stop, dino, &mut memo, &mut access) {
                                    skip = true;
                                    return;
                                }
                                full.clear();
                                full.extend_from_slice(&dp);
                                if dp.as_slice() != b"/" {
                                    full.push(b'/');
                                }
                                full.extend_from_slice(name);
                                if pat.needs_path() && !pat.match_path(&full) {
                                    return;
                                }
                                batch.add(&full, t);
                            });
                        }
                        batch.flush();
                    }
                });
            }
        });
    }
}

fn can_access(p: &[u8], mode: libc::c_int) -> bool {
    let Ok(c) = std::ffi::CString::new(p.to_vec()) else { return false };
    unsafe { libc::access(c.as_ptr(), mode) == 0 }
}

pub enum Scope {
    All,
    Children(u32),
    Subtree(u32),
}

/// How one mount presents a filesystem: mountpoint, the directory mounted there (bind
/// mounts), and directories covered by other mounts.
pub struct View {
    pub point: Vec<u8>,
    pub root: u32,
    pub hidden: HashSet<u32>,
    pub check_access: bool,
}

impl View {
    fn dir_path(
        &self,
        s: &Snapshot,
        ino: u32,
        memo: &mut HashMap<u32, Option<Rc<Vec<u8>>>>,
        depth: u32,
    ) -> Option<Rc<Vec<u8>>> {
        if let Some(v) = memo.get(&ino) {
            return v.clone();
        }
        let res = if ino == self.root {
            Some(Rc::new(if self.point.is_empty() { b"/".to_vec() } else { self.point.clone() }))
        } else if depth > 4096 || self.hidden.contains(&ino) {
            None
        } else {
            s.parent(ino).and_then(|(p, name)| {
                let name = name.to_vec();
                self.dir_path(s, p, memo, depth + 1).map(|pp| {
                    let mut v = Vec::with_capacity(pp.len() + 1 + name.len());
                    v.extend_from_slice(&pp);
                    if pp.as_slice() != b"/" {
                        v.push(b'/');
                    }
                    v.extend_from_slice(&name);
                    Rc::new(v)
                })
            })
        };
        memo.insert(ino, res.clone());
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: u32) -> u32 {
            (self.next() % n as u64) as u32
        }
    }

    const DIRS: u32 = 6;

    fn meta(ino: u32, v: i64) -> Meta {
        Meta { ino, gen: 0, mtime: v, ctime: v }
    }
    fn file(r: &mut Rng) -> Kid {
        Kid { ino: 1000 + r.below(500), ftype: ft::REG, tag: r.below(8), name: format!("f{}", r.below(120)).into_bytes().into() }
    }
    fn listing(r: &mut Rng, n: u32) -> Vec<Kid> {
        let mut seen = HashSet::new();
        (0..n).map(|_| file(r)).filter(|k| seen.insert(k.name.clone())).collect()
    }
    /// Root (2) with directories 10.. in it, each holding some files.
    fn base(r: &mut Rng) -> Snapshot {
        let root: Vec<Kid> = (0..DIRS).map(|i| Kid { ino: 10 + i, ftype: ft::DIR, tag: 0, name: format!("d{i}").into_bytes().into() }).collect();
        let lists: Vec<(Meta, Vec<Kid>)> = std::iter::once((meta(ROOT_INO, 1), root)).chain((0..DIRS).map(|i| (meta(10 + i, 1), listing(r, 80)))).collect();
        let items = lists.iter().map(|(m, k)| (*m, Kids::Ov(k))).collect();
        Snapshot::new(Base::owned(assemble(items), [7; 16], 1, State::default()))
    }
    /// Everything the snapshot lists, in a comparable form.
    fn dump(s: &Snapshot) -> Vec<(u32, Vec<u8>, u32, u8, u32)> {
        let mut v = Vec::new();
        for d in std::iter::once(ROOT_INO).chain(10..10 + DIRS) {
            if let Some(h) = s.dir(d) {
                s.for_kids_tagged(h, |ino, t, name, tag| v.push((d, name.to_vec(), ino, t, tag)));
            }
        }
        v.sort();
        v
    }
    fn change(r: &mut Rng, s: &Snapshot, step: i64) -> Delta {
        let mut d = Delta { st: State { txg: step as u64, ..Default::default() }, ..Default::default() };
        let dir = 10 + r.below(DIRS);
        match r.below(10) {
            0 => d.removed.push(dir),
            1 | 2 => d.dirs.push(OvDir { meta: meta(dir, step), kids: listing(r, 60) }),
            _ => {
                let mut names: Vec<Box<[u8]>> = Vec::new();
                if let Some(h) = s.dir(dir) {
                    s.for_kids(h, |_, _, n| names.push(n.into()));
                }
                let removed = names.into_iter().filter(|_| r.below(10) == 0).collect();
                let n = r.below(6);
                d.patches.push(DirPatch { meta: meta(dir, step), removed, added: listing(r, n) });
            }
        }
        d
    }

    #[test]
    fn replaying_a_log_equals_applying_each_change() {
        for seed in 1..=200u64 {
            let mut live = base(&mut Rng(seed));
            let mut restarted = base(&mut Rng(seed));
            let mut r = Rng(seed ^ 0xabcdef);
            let mut log = Vec::new();
            for step in 1..60 {
                let d = change(&mut r, &live, step);
                let bytes = live.encode_delta(&d);
                live.apply(d);
                log.push(Delta::decode(&bytes).expect("our own record decodes"));
            }
            restarted.replay(log);
            assert_eq!(dump(&live), dump(&restarted), "seed {seed}");
            assert_eq!(live.st, restarted.st);
        }
    }

    #[test]
    fn damaged_records_are_rejected_not_fatal() {
        let mut r = Rng(99);
        let s = base(&mut r);
        for step in 0..300 {
            let d = change(&mut r, &s, step);
            let bytes = s.encode_delta(&d);
            assert!(Delta::decode(&bytes).is_some());
            assert!(Delta::decode(&bytes[..r.below(bytes.len() as u32) as usize]).is_none(), "a cut-off record must not decode");
            let mut bad = bytes.clone();
            for _ in 0..4 {
                let at = r.below(bad.len() as u32) as usize;
                bad[at] = r.next() as u8;
            }
            let _ = Delta::decode(&bad); // the log's CRC catches these; decoding must just not panic
        }
    }
}
