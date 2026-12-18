//! Parallel bulk readers used by the indexer.
//!
//! * [`scan_dir_inodes`]: bitmap-guided inode-table pass, one group per task. It reads
//!   only the itable blocks that contain allocated inodes.
//! * [`read_dirs`]: reads directory data blocks for a set of directories, sorted by
//!   physical block and split across threads. Torn or bad blocks are retried once.
//! * [`read_inode_blocks`]: decodes specific inode-table blocks (used by the journal cursor).

use crate::dir::{self, BlockCsum};
use crate::extent::{self, MapStats, Run};
use crate::fs::{bgflags, feat, Fs, Superblock};
use crate::inode::{self, iflags, Inode};
use crate::{Error, Result};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct DirInode {
    pub inode: Inode,
    /// `system.data` xattr tail, only for inline-data directories.
    pub inline: Option<Box<[u8]>>,
}

#[derive(Debug, Default, Clone)]
pub struct InodeScanStats {
    pub groups_read: u64,
    pub groups_skipped: u64,
    pub itable_blocks_read: u64,
    pub inodes_in_use: u64,
    pub dirs: u64,
    pub inode_csum_bad: u64,
}

impl InodeScanStats {
    fn add(&mut self, o: &InodeScanStats) {
        self.groups_read += o.groups_read;
        self.groups_skipped += o.groups_skipped;
        self.itable_blocks_read += o.itable_blocks_read;
        self.inodes_in_use += o.inodes_in_use;
        self.dirs += o.dirs;
        self.inode_csum_bad += o.inode_csum_bad;
    }
}

pub fn default_threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 32)
}

fn uninit_capable(sb: &Superblock) -> bool {
    sb.feature_ro_compat & (feat::RO_GDT_CSUM | feat::RO_METADATA_CSUM) != 0
}

/// Decodes one inode slot. `None` for free slots and reserved non-root inodes.
fn decode(fs: &Fs, raw: &[u8], ino: u32, verify: bool, reserved_ok: bool) -> Option<DirInode> {
    if !reserved_ok && ino < fs.sb.first_ino && ino != 2 {
        return None;
    }
    let ind = inode::parse(raw, ino, fs.seed, verify);
    if ind.links == 0 && ind.mode == 0 {
        return None;
    }
    let inline = (ind.is_dir() && ind.flags & iflags::INLINE_DATA != 0)
        .then(|| inode::inline_xattr_data(raw).unwrap_or(&[]).into());
    Some(DirInode { inode: ind, inline })
}

fn scan_group(
    fs: &Fs,
    g: usize,
    verify: bool,
    out: &mut Vec<DirInode>,
    st: &mut InodeScanStats,
) -> Result<()> {
    let sb = &fs.sb;
    let gd = fs.groups[g];
    let ipg = sb.inodes_per_group as usize;
    let isz = sb.inode_size as usize;
    let bs = fs.block_size();
    let ipb = bs / isz;
    let uc = uninit_capable(sb);
    if uc && gd.flags & bgflags::INODE_UNINIT != 0 {
        st.groups_skipped += 1;
        return Ok(());
    }
    let used = if uc { ipg.saturating_sub(gd.itable_unused as usize) } else { ipg };
    if used == 0 {
        st.groups_skipped += 1;
        return Ok(());
    }
    st.groups_read += 1;
    let bitmap = fs.read_block(gd.inode_bitmap)?;
    let bit = |i: usize| bitmap[i / 8] & (1 << (i % 8)) != 0;
    let nblk = used.div_ceil(ipb);
    let needed = |b: usize| (b * ipb..((b + 1) * ipb).min(used)).any(bit);
    let mut buf = Vec::new();
    let mut b = 0;
    while b < nblk {
        if !needed(b) {
            b += 1;
            continue;
        }
        // Coalesce needed blocks into one read, tolerating small gaps.
        let start = b;
        let mut end = b + 1;
        let mut k = b + 1;
        while k < nblk && k - start < 1024 && k - end <= 4 {
            if needed(k) {
                end = k + 1;
            }
            k += 1;
        }
        fs.read_blocks(gd.inode_table + start as u64, end - start, &mut buf)?;
        st.itable_blocks_read += (end - start) as u64;
        for slot in start * ipb..(end * ipb).min(used) {
            if !bit(slot) {
                continue;
            }
            let off = (slot - start * ipb) * isz;
            let ino = (g * ipg + slot + 1) as u32;
            if let Some(d) = decode(fs, &buf[off..off + isz], ino, verify, false) {
                st.inodes_in_use += 1;
                if d.inode.csum_ok == Some(false) {
                    st.inode_csum_bad += 1;
                }
                if d.inode.is_dir() {
                    st.dirs += 1;
                    out.push(d);
                }
            }
        }
        b = end;
    }
    Ok(())
}

/// Reads every allocated inode and returns the directories, sorted by inode number.
pub fn scan_dir_inodes(
    fs: &Fs,
    verify: bool,
    threads: usize,
) -> Result<(Vec<DirInode>, InodeScanStats)> {
    let verify = verify && fs.sb.has_csum();
    let n = fs.groups.len();
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<(Vec<DirInode>, InodeScanStats)>> = Mutex::new(Vec::new());
    let err: Mutex<Option<Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..threads.max(1) {
            s.spawn(|| {
                let mut out = Vec::new();
                let mut st = InodeScanStats::default();
                loop {
                    let g = next.fetch_add(1, Ordering::Relaxed);
                    if g >= n {
                        break;
                    }
                    if let Err(e) = scan_group(fs, g, verify, &mut out, &mut st) {
                        *err.lock().unwrap() = Some(e);
                        next.store(n, Ordering::Relaxed);
                        break;
                    }
                }
                results.lock().unwrap().push((out, st));
            });
        }
    });
    if let Some(e) = err.into_inner().unwrap() {
        return Err(e);
    }
    let mut all = Vec::new();
    let mut st = InodeScanStats::default();
    for (v, s) in results.into_inner().unwrap() {
        all.extend(v);
        st.add(&s);
    }
    all.sort_unstable_by_key(|d| d.inode.ino);
    Ok((all, st))
}

/// The itable block that holds `ino`.
pub fn inode_block(fs: &Fs, ino: u32) -> Option<u64> {
    let sb = &fs.sb;
    if ino == 0 || ino > sb.inodes_count {
        return None;
    }
    let ipg = sb.inodes_per_group;
    let g = ((ino - 1) / ipg) as usize;
    let slot = ((ino - 1) % ipg) as u64;
    let ipb = (sb.block_size / sb.inode_size as u32) as u64;
    Some(fs.groups.get(g)?.inode_table + slot / ipb)
}

/// Decodes every inode slot in the given filesystem blocks. Blocks that aren't part of
/// an inode table are ignored. Returns `(ino, None)` for free slots.
pub fn read_inode_blocks(
    fs: &Fs,
    blocks: &[u64],
    verify: bool,
) -> Result<Vec<(u32, Option<DirInode>)>> {
    read_inode_blocks_inner(fs, blocks, verify, false)
}

fn read_inode_blocks_inner(
    fs: &Fs,
    blocks: &[u64],
    verify: bool,
    reserved_ok: bool,
) -> Result<Vec<(u32, Option<DirInode>)>> {
    let sb = &fs.sb;
    let verify = verify && sb.has_csum();
    let bs = fs.block_size();
    let isz = sb.inode_size as usize;
    let ipb = bs / isz;
    let ipg = sb.inodes_per_group as usize;
    let it_blocks = (ipg * isz).div_ceil(bs) as u64;
    let table = &fs.itables;
    let uc = uninit_capable(sb);
    // Keep only inode-table blocks: a journal transaction also logs bitmaps, extent and
    // directory blocks, which say nothing about which inodes changed.
    let mut want: Vec<(u64, u64, usize)> = Vec::new();
    for &blk in blocks {
        let i = table.partition_point(|&(s, _)| s <= blk);
        if i == 0 {
            continue;
        }
        let (start, g) = table[i - 1];
        if blk < start + it_blocks {
            want.push((blk, start, g as usize));
        }
    }
    want.sort_unstable();
    want.dedup();
    let mut bitmaps: HashMap<usize, Option<Vec<u8>>> = HashMap::new();
    for &(_, _, g) in &want {
        if let std::collections::hash_map::Entry::Vacant(e) = bitmaps.entry(g) {
            // Read from disk, not from the descriptors loaded at open: a group's
            // "no inodes in use" flag clears the first time an inode is created in it.
            let gd = fs.fresh_group(g as u32)?;
            e.insert(if uc && gd.flags & bgflags::INODE_UNINIT != 0 {
                None
            } else {
                Some(fs.read_block(gd.inode_bitmap)?)
            });
        }
    }
    let one = |&(blk, start, g): &(u64, u64, usize), out: &mut Vec<(u32, Option<DirInode>)>| -> Result<()> {
        let bm = &bitmaps[&g];
        let raw = fs.read_block(blk)?;
        let base = (blk - start) as usize * ipb;
        for k in 0..ipb {
            let slot = base + k;
            if slot >= ipg {
                break;
            }
            let ino = (g * ipg + slot + 1) as u32;
            if !reserved_ok && ino < sb.first_ino && ino != 2 {
                continue;
            }
            let used = bm.as_ref().is_some_and(|b| b[slot / 8] & (1 << (slot % 8)) != 0);
            let r = &raw[k * isz..(k + 1) * isz];
            // Only directories matter to callers; skip the checksum and decode for the rest.
            // (A torn read that hides a directory is re-checked by the caller.)
            let is_dir = u16::from_le_bytes([r[0], r[1]]) & 0xF000 == 0x4000;
            let d = if used && (is_dir || reserved_ok) { decode(fs, r, ino, verify, reserved_ok) } else { None };
            out.push((ino, d));
        }
        Ok(())
    };
    let threads = if want.len() < 64 { 1 } else { default_threads() };
    let chunk = want.len().div_ceil(threads).max(1);
    let parts: Vec<Result<Vec<(u32, Option<DirInode>)>>> = std::thread::scope(|s| {
        let hs: Vec<_> = want
            .chunks(chunk)
            .map(|c| {
                let one = &one;
                s.spawn(move || {
                    let mut out = Vec::with_capacity(c.len() * ipb);
                    for w in c {
                        one(w, &mut out)?;
                    }
                    Ok(out)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(Error::Corrupt("inode reader panicked".into())))).collect()
    });
    let mut out = Vec::new();
    for p in parts {
        out.extend(p?);
    }
    Ok(out)
}

/// Reads specific inodes by number (reserved inodes such as the journal included).
pub fn read_inodes(fs: &Fs, inos: &[u32], verify: bool) -> Result<Vec<(u32, Option<DirInode>)>> {
    let blocks: Vec<u64> = inos.iter().filter_map(|&i| inode_block(fs, i)).collect();
    let mut want: Vec<u32> = inos.to_vec();
    want.sort_unstable();
    Ok(read_inode_blocks_inner(fs, &blocks, verify, true)?
        .into_iter()
        .filter(|(i, _)| want.binary_search(i).is_ok())
        .collect())
}

#[derive(Debug, Default, Clone)]
pub struct DirReadStats {
    pub blocks: u64,
    pub reads: u64,
    pub csum: [u64; 5],
    pub retried_ok: u64,
    pub map_errors: u64,
    pub parse_errors: u64,
    pub extent_blocks: u64,
}

/// Directory contents, grouped by the input directory order.
#[derive(Debug, Default)]
pub struct DirRead {
    /// `start[i]..start[i+1]` are the entries of input dir `i`.
    pub start: Vec<u32>,
    pub ino: Vec<u32>,
    pub ftype: Vec<u8>,
    pub nlen: Vec<u8>,
    pub noff: Vec<u32>,
    pub names: Vec<u8>,
    /// Where in its directory each entry was read from: the logical block number
    /// (0 for inline directories). A caller that learns which blocks of a directory
    /// changed can replace exactly the entries tagged with them.
    pub tag: Vec<u32>,
    /// Input indices of dirs that could not be read reliably (caller should use getdents).
    pub bad: Vec<usize>,
    pub stats: DirReadStats,
}

impl DirRead {
    pub fn name(&self, e: usize) -> &[u8] {
        let o = self.noff[e] as usize;
        &self.names[o..o + self.nlen[e] as usize]
    }
    /// Builds a `DirRead` from already-listed children (e.g. from getdents).
    /// Builds a `DirRead` from `(inode, type, tag, name)` lists, one per directory.
    pub fn from_lists(lists: &[Vec<(u32, u8, u32, Vec<u8>)>]) -> DirRead {
        let mut d = DirRead { start: vec![0], ..Default::default() };
        for l in lists {
            for (ino, ft, tag, name) in l {
                d.ino.push(*ino);
                d.ftype.push(*ft);
                d.tag.push(*tag);
                d.nlen.push(name.len().min(255) as u8);
                d.noff.push(d.names.len() as u32);
                d.names.extend_from_slice(&name[..name.len().min(255)]);
            }
            d.start.push(d.ino.len() as u32);
        }
        d
    }
}

#[derive(Clone, Copy)]
struct RawEnt {
    dir: u32,
    ino: u32,
    ftype: u8,
    nlen: u8,
    off: u32,
    tag: u32,
}

#[derive(Default)]
struct Part {
    ents: Vec<RawEnt>,
    names: Vec<u8>,
    bad: Vec<u32>,
    st: DirReadStats,
}

impl Part {
    fn push(&mut self, dir: u32, e: dir::RawEntry, tag: u32) {
        if e.name == b"." || e.name == b".." {
            return;
        }
        let off = self.names.len() as u32;
        self.names.extend_from_slice(e.name);
        self.ents.push(RawEnt { dir, ino: e.ino, ftype: e.file_type, nlen: e.name.len() as u8, off, tag });
    }
}

fn parse_block(
    part: &mut Part,
    block: &[u8],
    d: &DirInode,
    di: u32,
    lblk: u32,
    seed: Option<u32>,
) -> std::result::Result<BlockCsum, ()> {
    let is_htree = d.inode.flags & iflags::INDEX != 0;
    let (region, cs) = dir::leaf_region(block, lblk, is_htree, seed);
    if cs == BlockCsum::Bad {
        return Err(());
    }
    let mark = (part.ents.len(), part.names.len());
    let mut tmp: Vec<(u32, u8, std::ops::Range<usize>)> = Vec::new();
    let base = block.as_ptr() as usize;
    let r = dir::parse_entries(region, |e| {
        let s = e.name.as_ptr() as usize - base;
        tmp.push((e.ino, e.file_type, s..s + e.name.len()));
    });
    if r.is_err() {
        part.ents.truncate(mark.0);
        part.names.truncate(mark.1);
        return Err(());
    }
    for (ino, ft, rg) in tmp {
        part.push(di, dir::RawEntry { ino, file_type: ft, name: &block[rg] }, lblk);
    }
    Ok(cs)
}

/// The entries found in some blocks of one directory.
pub struct DirBlocks {
    /// Every logical block the directory has now, sorted.
    pub mapped: Vec<u32>,
    /// The logical blocks that were read.
    pub read: Vec<u32>,
    /// `(inode, type, logical block, name)` for each entry in the blocks read.
    pub entries: Vec<(u32, u8, u32, Vec<u8>)>,
}

/// Reads only the blocks of directory `d` whose physical block number is in `wanted`
/// (the blocks a journal transaction logged, say). A directory with thousands of blocks
/// that gained one file costs one block read this way.
///
/// Returns `None` when the directory can't be handled block by block (inline data, an
/// unreadable block map, or a block that fails its checksum twice): read it whole.
pub fn read_dir_blocks(fs: &Fs, d: &DirInode, verify: bool, wanted: &std::collections::HashSet<u64>) -> Result<Option<DirBlocks>> {
    if d.inode.flags & iflags::INLINE_DATA != 0 {
        return Ok(None);
    }
    let seed = (verify && fs.sb.has_csum()).then(|| inode::inode_seed(fs.seed, d.inode.ino, d.inode.generation));
    let mut runs: Vec<Run> = Vec::new();
    let mut ms = MapStats::default();
    let r = if d.inode.flags & iflags::EXTENTS != 0 {
        extent::map_extents(fs, &d.inode.i_block, seed, &mut runs, &mut ms)
    } else {
        extent::map_blockmap(fs, &d.inode.i_block, d.inode.size, &mut runs, &mut ms)
    };
    if r.is_err() {
        return Ok(None);
    }
    let mut out = DirBlocks { mapped: Vec::new(), read: Vec::new(), entries: Vec::new() };
    let one = [d.clone()];
    for run in &runs {
        for k in 0..run.len {
            let (lblk, pblk) = (run.lblk + k, run.pblk + k as u64);
            out.mapped.push(lblk);
            if !wanted.contains(&pblk) {
                continue;
            }
            let mut part = Part::default();
            let mut ok = false;
            // A block caught mid-update fails its checksum: read it once more.
            for _ in 0..2 {
                let block = fs.read_block(pblk)?;
                part = Part::default();
                if parse_block(&mut part, &block, &one[0], 0, lblk, seed).is_ok() {
                    ok = true;
                    break;
                }
            }
            if !ok {
                return Ok(None);
            }
            out.read.push(lblk);
            for e in &part.ents {
                let name = part.names[e.off as usize..e.off as usize + e.nlen as usize].to_vec();
                out.entries.push((e.ino, e.ftype, e.tag, name));
            }
        }
    }
    out.mapped.sort_unstable();
    Ok(Some(out))
}

/// Reads the entries of `dirs` (excluding `.` and `..`).
pub fn read_dirs(fs: &Fs, dirs: &[DirInode], verify: bool, threads: usize) -> Result<DirRead> {
    let verify = verify && fs.sb.has_csum();
    let bs = fs.block_size();
    let seeds: Vec<Option<u32>> = dirs
        .iter()
        .map(|d| verify.then(|| inode::inode_seed(fs.seed, d.inode.ino, d.inode.generation)))
        .collect();

    // Map logical directory blocks to physical blocks; inline dirs are parsed directly.
    let mut inline_part = Part::default();
    let mut work: Vec<(u64, u32, u32)> = Vec::new();
    let mut runs: Vec<Run> = Vec::new();
    let mut ms = MapStats::default();
    for (i, d) in dirs.iter().enumerate() {
        let di = i as u32;
        if d.inode.flags & iflags::INLINE_DATA != 0 {
            let mut ok = dir::parse_entries(&d.inode.i_block[4..], |e| inline_part.push(di, e, 0)).is_ok();
            if let Some(x) = &d.inline {
                ok &= dir::parse_entries(x, |e| inline_part.push(di, e, 0)).is_ok();
            }
            if !ok {
                inline_part.bad.push(di);
                inline_part.st.parse_errors += 1;
            }
            continue;
        }
        runs.clear();
        let r = if d.inode.flags & iflags::EXTENTS != 0 {
            extent::map_extents(fs, &d.inode.i_block, seeds[i], &mut runs, &mut ms)
        } else {
            extent::map_blockmap(fs, &d.inode.i_block, d.inode.size, &mut runs, &mut ms)
        };
        if r.is_err() {
            inline_part.bad.push(di);
            inline_part.st.map_errors += 1;
            continue;
        }
        for run in &runs {
            for k in 0..run.len {
                work.push((run.pblk + k as u64, di, run.lblk + k));
            }
        }
    }
    inline_part.st.extent_blocks = ms.extent_blocks;
    work.sort_unstable();

    // Split the sorted block list into contiguous chunks, one stream of reads per worker.
    let nthreads = threads.max(1).min(work.len().max(1));
    let chunk = work.len().div_ceil(nthreads).max(1);
    let chunks: Vec<&[(u64, u32, u32)]> = work.chunks(chunk).collect();
    let next = AtomicUsize::new(0);
    let parts: Mutex<Vec<(usize, Part)>> = Mutex::new(Vec::new());
    let err: Mutex<Option<Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..nthreads {
            s.spawn(|| loop {
                let ci = next.fetch_add(1, Ordering::Relaxed);
                if ci >= chunks.len() {
                    break;
                }
                let w = chunks[ci];
                let mut part = Part::default();
                let mut buf = Vec::new();
                let mut i = 0;
                while i < w.len() {
                    let start = w[i].0;
                    let mut j = i + 1;
                    while j < w.len() && j - i < 256 && w[j].0 == start + (j - i) as u64 {
                        j += 1;
                    }
                    if let Err(e) = fs.read_blocks(start, j - i, &mut buf) {
                        *err.lock().unwrap() = Some(e);
                        return;
                    }
                    part.st.reads += 1;
                    for (k, &(pblk, di, lblk)) in w[i..j].iter().enumerate() {
                        part.st.blocks += 1;
                        let d = &dirs[di as usize];
                        let block = &buf[k * bs..(k + 1) * bs];
                        match parse_block(&mut part, block, d, di, lblk, seeds[di as usize]) {
                            Ok(cs) => part.st.csum[cs as usize] += 1,
                            Err(()) => {
                                // Possibly torn by a concurrent update: re-read once.
                                let again = fs.read_block(pblk).ok();
                                let r = again
                                    .as_deref()
                                    .map(|b| parse_block(&mut part, b, d, di, lblk, seeds[di as usize]));
                                match r {
                                    Some(Ok(cs)) => {
                                        part.st.retried_ok += 1;
                                        part.st.csum[cs as usize] += 1;
                                    }
                                    _ => {
                                        part.st.csum[BlockCsum::Bad as usize] += 1;
                                        part.st.parse_errors += 1;
                                        part.bad.push(di);
                                    }
                                }
                            }
                        }
                    }
                    i = j;
                }
                parts.lock().unwrap().push((ci, part));
            });
        }
    });
    if let Some(e) = err.into_inner().unwrap() {
        return Err(e);
    }
    let mut parts = parts.into_inner().unwrap();
    parts.sort_unstable_by_key(|p| p.0);
    let mut all: Vec<Part> = vec![inline_part];
    all.extend(parts.into_iter().map(|p| p.1));

    // Merge: group by dir in input order, copying names so offsets come out monotonic.
    let mut bad = vec![false; dirs.len()];
    let mut st = DirReadStats::default();
    for p in &all {
        for &b in &p.bad {
            bad[b as usize] = true;
        }
        st.blocks += p.st.blocks;
        st.reads += p.st.reads;
        st.retried_ok += p.st.retried_ok;
        st.map_errors += p.st.map_errors;
        st.parse_errors += p.st.parse_errors;
        st.extent_blocks += p.st.extent_blocks;
        for k in 0..5 {
            st.csum[k] += p.st.csum[k];
        }
    }
    let mut count = vec![0u32; dirs.len() + 1];
    for p in &all {
        for e in &p.ents {
            if !bad[e.dir as usize] {
                count[e.dir as usize + 1] += 1;
            }
        }
    }
    for i in 0..dirs.len() {
        count[i + 1] += count[i];
    }
    let total = count[dirs.len()] as usize;
    let mut pos: Vec<u32> = count[..dirs.len()].to_vec();
    let mut src: Vec<(u32, u32)> = vec![(0, 0); total];
    let mut out = DirRead {
        start: count,
        ino: vec![0; total],
        ftype: vec![0; total],
        nlen: vec![0; total],
        noff: vec![0; total],
        names: Vec::new(),
        tag: vec![0; total],
        bad: Vec::new(),
        stats: st,
    };
    for (pi, p) in all.iter().enumerate() {
        for e in &p.ents {
            if bad[e.dir as usize] {
                continue;
            }
            let at = pos[e.dir as usize] as usize;
            pos[e.dir as usize] += 1;
            out.ino[at] = e.ino;
            out.tag[at] = e.tag;
            out.ftype[at] = e.ftype;
            out.nlen[at] = e.nlen;
            src[at] = (pi as u32, e.off);
        }
    }
    let name_bytes: usize = out.nlen.iter().map(|&n| n as usize).sum();
    out.names.reserve_exact(name_bytes);
    for at in 0..total {
        let (pi, off) = src[at];
        let n = out.nlen[at] as usize;
        out.noff[at] = out.names.len() as u32;
        out.names.extend_from_slice(&all[pi as usize].names[off as usize..off as usize + n]);
    }
    out.bad = (0..dirs.len()).filter(|&i| bad[i]).collect();
    Ok(out)
}
