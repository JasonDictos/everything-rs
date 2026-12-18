//! A mounted btrfs subvolume, read through `BTRFS_IOC_TREE_SEARCH_V2`.
//!
//! The ioctl walks the subvolume's b-tree in the kernel, so it works the same on every
//! RAID profile and device layout. It needs CAP_SYS_ADMIN. One caveat: btrfs holds
//! recent directory updates outside the tree ("delayed items") until a transaction
//! commit, so callers that need the latest state should `syncfs` first.
//!
//! The change cursor is a transaction id. Every tree node records the transaction that
//! last wrote it, and a search with `min_transid` never descends into older nodes, so
//! listing what changed since a transaction costs I/O proportional to the change. This
//! is the mechanism behind `btrfs subvolume find-new`.

use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::Path;

const IOC_TREE_SEARCH_V2: libc::c_ulong = 0xC070_9411;
const IOC_INO_LOOKUP: libc::c_ulong = 0xD000_9412;
const IOC_FS_INFO: libc::c_ulong = 0x8400_941F;
const FS_INFO_FLAG_GENERATION: u64 = 1 << 1;

const KEY_SIZE: usize = 104;
const ARGS_HEADER: usize = KEY_SIZE + 8;
const ITEM_HEADER: usize = 32;

const INODE_ITEM: u32 = 1;
const DIR_INDEX: u32 = 96;
const ROOT_ITEM: u8 = 132;
/// Object id of a subvolume's root directory, and the first regular inode number.
pub const ROOT_DIR: u64 = 256;
const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;

/// Search bounds: keys are ordered by (objectid, type, offset), and the search returns
/// those between `min` and `max` inclusive that live in nodes written at or after
/// `min_transid`.
#[derive(Clone, Copy)]
struct Range {
    min: (u64, u32, u64),
    max: (u64, u32, u64),
    min_transid: u64,
}

pub struct Item<'a> {
    pub objectid: u64,
    pub kind: u32,
    pub offset: u64,
    pub data: &'a [u8],
}

/// One directory entry.
pub struct Entry<'a> {
    pub name: &'a [u8],
    /// Inode number within this subvolume (meaningless if `subvolume`).
    pub ino: u64,
    /// btrfs file type: 1 regular, 2 directory, 3 char, 4 block, 5 fifo, 6 socket, 7 symlink.
    pub ftype: u8,
    /// The entry is the root of another subvolume or snapshot (its own inode space).
    pub subvolume: bool,
    /// The entry's index number in its directory. Numbers only grow: a new entry always
    /// gets one above every earlier entry's, and a deleted one's is never reused.
    pub index: u64,
}

/// A directory inode's change markers. `version` is bumped on every change to the
/// directory, so equal states mean equal contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirState {
    pub ino: u64,
    /// The directory's size: btrfs keeps it at twice the total length of the names in
    /// it, which makes it a checksum of sorts for a listing.
    pub size: u64,
    pub version: u64,
    pub ctime_ns: i64,
    pub mtime_ns: i64,
}

/// An [`Entry`] that owns its name.
pub struct OwnedEntry {
    pub name: Vec<u8>,
    pub ino: u64,
    pub ftype: u8,
    pub subvolume: bool,
    pub index: u64,
}

/// Decodes a directory-index item.
fn entry<'a>(it: &Item<'a>) -> Option<Entry<'a>> {
    let d = it.data;
    if it.kind != DIR_INDEX || d.len() < 30 {
        return None;
    }
    let name_len = le16(d, 27) as usize;
    if d.len() < 30 + name_len {
        return None;
    }
    Some(Entry { name: &d[30..30 + name_len], ino: le64(d, 0), ftype: d[29], subvolume: d[8] == ROOT_ITEM, index: it.offset })
}

pub struct Subvolume {
    dir: File,
    pub fsid: [u8; 16],
    /// Tree (subvolume) id.
    pub id: u64,
}

fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}

/// A reusable ioctl buffer (one per thread).
pub struct Buf(Vec<u64>);

impl Buf {
    pub fn new() -> Buf {
        // u64 storage keeps the kernel struct aligned; 256 KiB holds a few thousand entries.
        Buf(vec![0u64; (ARGS_HEADER + (256 << 10)) / 8])
    }
    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: plain bytes over initialized u64s.
        unsafe { std::slice::from_raw_parts_mut(self.0.as_mut_ptr() as *mut u8, self.0.len() * 8) }
    }
}

impl Default for Buf {
    fn default() -> Self {
        Buf::new()
    }
}

impl Subvolume {
    /// Opens the subvolume that contains `path` (normally its mount point).
    pub fn open(path: &Path) -> io::Result<Subvolume> {
        let dir = File::open(path)?;
        let mut info = vec![0u64; 128];
        info[6] = FS_INFO_FLAG_GENERATION;
        // SAFETY: a 1024-byte buffer, as the ioctl expects.
        if unsafe { libc::ioctl(dir.as_raw_fd(), IOC_FS_INFO as _, info.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut fsid = [0u8; 16];
        fsid[..8].copy_from_slice(&info[2].to_le_bytes());
        fsid[8..].copy_from_slice(&info[3].to_le_bytes());
        // treeid 0 + the root directory's object id: the kernel fills in our tree id.
        let mut look = vec![0u64; 512];
        look[1] = ROOT_DIR;
        // SAFETY: a 4096-byte buffer, as the ioctl expects.
        if unsafe { libc::ioctl(dir.as_raw_fd(), IOC_INO_LOOKUP as _, look.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Subvolume { dir, fsid, id: look[0] })
    }

    /// The filesystem's current transaction id. Changes made now are stamped with it,
    /// so a cursor taken here must be searched *inclusively* later.
    pub fn generation(&self) -> io::Result<u64> {
        let mut info = vec![0u64; 128];
        info[6] = FS_INFO_FLAG_GENERATION;
        // SAFETY: a 1024-byte buffer, as the ioctl expects.
        if unsafe { libc::ioctl(self.dir.as_raw_fd(), IOC_FS_INFO as _, info.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if info[6] & FS_INFO_FLAG_GENERATION == 0 || info[7] == 0 {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "kernel does not report the btrfs generation"));
        }
        Ok(info[7])
    }

    /// One ioctl call: items in `r`, starting at `r.min`. Returns how many were returned.
    fn search(&self, r: &Range, buf: &mut Buf, f: impl FnMut(Item)) -> io::Result<(u32, Option<(u64, u32, u64)>)> {
        self.search_n(r, u32::MAX, buf, f)
    }

    /// Like [`Self::search`], returning at most `limit` items.
    fn search_n(&self, r: &Range, limit: u32, buf: &mut Buf, mut f: impl FnMut(Item)) -> io::Result<(u32, Option<(u64, u32, u64)>)> {
        let b = buf.bytes();
        let cap = b.len() - ARGS_HEADER;
        b[..ARGS_HEADER].fill(0);
        let put = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
        put(b, 8, r.min.0);
        put(b, 16, r.max.0);
        put(b, 24, r.min.2);
        put(b, 32, r.max.2);
        put(b, 40, r.min_transid);
        put(b, 48, u64::MAX);
        b[56..60].copy_from_slice(&r.min.1.to_le_bytes());
        b[60..64].copy_from_slice(&r.max.1.to_le_bytes());
        b[64..68].copy_from_slice(&limit.to_le_bytes());
        put(b, KEY_SIZE, cap as u64);
        // SAFETY: the buffer is ARGS_HEADER + cap bytes, and buf_size says so.
        if unsafe { libc::ioctl(self.dir.as_raw_fd(), IOC_TREE_SEARCH_V2 as _, b.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let n = le32(b, 64);
        let mut p = ARGS_HEADER;
        let mut last = None;
        for _ in 0..n {
            if p + ITEM_HEADER > b.len() {
                break;
            }
            let (objectid, offset, kind, len) = (le64(b, p + 8), le64(b, p + 16), le32(b, p + 24), le32(b, p + 28) as usize);
            p += ITEM_HEADER;
            if p + len > b.len() {
                break;
            }
            f(Item { objectid, kind, offset, data: &b[p..p + len] });
            last = Some((objectid, kind, offset));
            p += len;
        }
        Ok((n, last))
    }

    /// Calls `f` for every entry of directory `ino`, in creation order.
    pub fn read_dir(&self, ino: u64, buf: &mut Buf, f: impl FnMut(Entry)) -> io::Result<()> {
        self.read_dir_range(ino, 0, u64::MAX, buf, f).map(|_| ())
    }

    /// Calls `f` for the entries of directory `ino` that live in tree leaves written in
    /// transaction `min_transid` or later, in index order. That is every entry added
    /// since then, plus the unchanged neighbours that share a leaf with a change.
    /// Deleted entries are simply absent.
    pub fn changed_entries(&self, ino: u64, min_transid: u64, buf: &mut Buf, mut f: impl FnMut(Entry)) -> io::Result<()> {
        let mut r = Range { min: (ino, DIR_INDEX, 0), max: (ino, DIR_INDEX, u64::MAX), min_transid };
        loop {
            let (n, last) = self.search(&r, buf, |it| {
                if let Some(e) = entry(&it) {
                    f(e);
                }
            })?;
            match last {
                Some((_, _, off)) if n > 0 && off < u64::MAX => r.min.2 = off + 1,
                _ => return Ok(()),
            }
        }
    }

    /// The first directory-index number at or after `from` in directory `ino`.
    pub fn index_at_or_after(&self, ino: u64, from: u64, buf: &mut Buf) -> io::Result<Option<u64>> {
        let r = Range { min: (ino, DIR_INDEX, from), max: (ino, DIR_INDEX, u64::MAX), min_transid: 0 };
        Ok(self.search_n(&r, 1, buf, |_| {})?.1.map(|k| k.2))
    }

    /// Reads a whole directory into memory. A huge directory (a browser cache with
    /// 100k+ entries) is split into index ranges that are read on `threads` threads.
    pub fn read_dir_owned(&self, ino: u64, threads: usize, buf: &mut Buf) -> io::Result<Vec<OwnedEntry>> {
        let own = |e: Entry| OwnedEntry { name: e.name.to_vec(), ino: e.ino, ftype: e.ftype, subvolume: e.subvolume, index: e.index };
        let mut out = Vec::new();
        // One call first: nearly every directory fits in it.
        let r = Range { min: (ino, DIR_INDEX, 0), max: (ino, DIR_INDEX, u64::MAX), min_transid: 0 };
        let (n, last) = self.search(&r, buf, |it| {
            if let Some(e) = entry(&it) {
                out.push(own(e));
            }
        })?;
        let Some((_, _, done)) = last.filter(|_| n > 0) else { return Ok(out) };
        if done == u64::MAX || self.index_at_or_after(ino, done + 1, buf)?.is_none() {
            return Ok(out);
        }
        // More to come. Index numbers only grow, so doubling finds an upper bound fast.
        let start = done + 1;
        let mut end = start.saturating_add((out.len() as u64 * 4).max(1024));
        while end < u64::MAX / 2 && self.index_at_or_after(ino, end, buf)?.is_some() {
            end = end.saturating_mul(2);
        }
        let parts = if threads > 1 && end - start > 20_000 { threads as u64 } else { 1 };
        let step = (end - start).div_ceil(parts).max(1);
        let ranges: Vec<(u64, u64)> = (0..parts).map(|i| (start + i * step, (start + (i + 1) * step - 1).min(end))).filter(|r| r.0 <= r.1).collect();
        let chunks: Vec<io::Result<Vec<OwnedEntry>>> = std::thread::scope(|s| {
            let handles: Vec<_> = ranges
                .iter()
                .map(|&(lo, hi)| {
                    s.spawn(move || {
                        let mut v = Vec::new();
                        self.read_dir_range(ino, lo, hi, &mut Buf::new(), |e| v.push(own(e)))?;
                        Ok(v)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(io::Error::other("directory reader panicked")))).collect()
        });
        for c in chunks {
            out.extend(c?);
        }
        Ok(out)
    }

    /// Calls `f` for the entries of `ino` with index numbers in `[lo, hi]`.
    fn read_dir_range(&self, ino: u64, lo: u64, hi: u64, buf: &mut Buf, mut f: impl FnMut(Entry)) -> io::Result<()> {
        let mut r = Range { min: (ino, DIR_INDEX, lo), max: (ino, DIR_INDEX, hi), min_transid: 0 };
        loop {
            let (n, last) = self.search(&r, buf, |it| {
                if let Some(e) = entry(&it) {
                    f(e);
                }
            })?;
            match last {
                Some((_, _, off)) if n > 0 && off < hi => r.min.2 = off + 1,
                _ => return Ok(()),
            }
        }
    }

    /// Directories whose inode was written in transaction `min_transid` or later: every
    /// directory that gained, lost or renamed an entry since then (and a few that only
    /// had their timestamps touched), with the state of their inode.
    pub fn changed_dirs(&self, min_transid: u64, buf: &mut Buf) -> io::Result<Vec<DirState>> {
        let mut out = Vec::new();
        let mut r = Range { min: (ROOT_DIR, 0, 0), max: (u64::MAX, 255, u64::MAX), min_transid };
        loop {
            let (n, last) = self.search(&r, buf, |it| {
                let d = it.data;
                if it.kind == INODE_ITEM && d.len() >= 148 && le64(d, 8) >= min_transid && le32(d, 52) & S_IFMT == S_IFDIR {
                    let ns = |o: usize| (le64(d, o) as i64).wrapping_mul(1_000_000_000).wrapping_add(le32(d, o + 8) as i64);
                    out.push(DirState { ino: it.objectid, size: le64(d, 16), version: le64(d, 72), ctime_ns: ns(124), mtime_ns: ns(136) });
                }
            })?;
            let Some((obj, _, _)) = last else { return Ok(out) };
            // Only inode items matter, and they are the first item of each object: skip
            // the rest of it (extents of a big file, entries of a big directory).
            if n == 0 || obj == u64::MAX {
                return Ok(out);
            }
            r.min = (obj + 1, 0, 0);
        }
    }

    /// Whether inode `ino` still exists in this subvolume.
    pub fn inode_exists(&self, ino: u64, buf: &mut Buf) -> io::Result<bool> {
        let r = Range { min: (ino, INODE_ITEM, 0), max: (ino, INODE_ITEM, 0), min_transid: 0 };
        Ok(self.search_n(&r, 1, buf, |_| {})?.0 > 0)
    }

    /// Inode number of the directory this handle was opened on.
    pub fn opened_ino(&self) -> io::Result<u64> {
        use std::os::unix::fs::MetadataExt;
        Ok(self.dir.metadata()?.ino())
    }
}
