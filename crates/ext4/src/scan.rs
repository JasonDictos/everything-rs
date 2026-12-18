//! Bulk namespace enumeration in two passes, with no per-file syscalls:
//!
//! 1. **Inode pass:** read the inode bitmap and the used part of each group's inode
//!    table in large sequential chunks, and decode every allocated inode.
//! 2. **Directory pass:** map every directory's data blocks, sort them by physical
//!    location, read them in coalesced runs, and parse the entries.

use crate::dir::{self, BlockCsum};
use crate::extent::{self, MapStats, Run};
use crate::fs::{bgflags, feat, Fs};
use crate::inode::{self, iflags, Inode};
use crate::Result;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct DirEntry {
    pub parent: u32,
    pub ino: u32,
    pub file_type: u8,
    pub name: Box<[u8]>,
}

#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Verify metadata_csum checksums (inodes, dir blocks, extent blocks).
    pub verify: bool,
    /// Maximum blocks to coalesce into one read in the directory pass.
    pub max_run_blocks: usize,
    /// Bytes per inode-table read in the inode pass.
    pub itable_chunk: usize,
}

impl Default for Options {
    fn default() -> Self {
        Options { verify: true, max_run_blocks: 256, itable_chunk: 4 << 20 }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub groups: u32,
    pub groups_inode_uninit: u32,
    pub inodes_scanned: u64,
    pub inodes_in_use: u64,
    pub inode_csum_bad: u64,
    pub dirs: u64,
    pub files: u64,
    pub symlinks: u64,
    pub other: u64,
    pub htree_dirs: u64,
    pub inline_dirs: u64,
    pub encrypted_dirs: u64,
    pub casefold_dirs: u64,
    pub dir_blocks: u64,
    pub dir_block_csum: [u64; 5], // NotChecked, Ok, Bad, HtreeNode, Missing
    pub dir_parse_errors: u64,
    pub dir_map_errors: u64,
    pub entries: u64,
    pub dotdot_mismatch: u64,
    pub map: (u64, u64, u64), // extent blocks, extent csum bad, indirect blocks
    pub pass1: Duration,
    pub pass2: Duration,
    pub reads: u64,
    pub bytes_read: u64,
}

pub struct ScanResult {
    pub inodes: HashMap<u32, Inode>,
    pub entries: Vec<DirEntry>,
    pub stats: Stats,
    /// Directories that failed to map or parse; a real indexer re-reads these with getdents.
    pub bad_dirs: Vec<u32>,
}

pub fn scan(fs: &Fs, opt: Options) -> Result<ScanResult> {
    let sb = &fs.sb;
    let verify = opt.verify && sb.has_csum();
    let isz = sb.inode_size as usize;
    let ipg = sb.inodes_per_group as usize;
    let uninit_capable = sb.feature_ro_compat & (feat::RO_GDT_CSUM | feat::RO_METADATA_CSUM) != 0;
    let mut st = Stats { groups: fs.groups.len() as u32, ..Default::default() };
    let mut inodes: HashMap<u32, Inode> = HashMap::new();
    // Inline-data directories need the raw inode (for the system.data xattr).
    let mut inline_raw: HashMap<u32, Vec<u8>> = HashMap::new();

    // Pass 1: inode tables.
    let t1 = Instant::now();
    let mut bitmap = Vec::new();
    let mut table = Vec::new();
    for (g, gd) in fs.groups.iter().enumerate() {
        if uninit_capable && gd.flags & bgflags::INODE_UNINIT != 0 {
            st.groups_inode_uninit += 1;
            continue;
        }
        let used = if uninit_capable {
            ipg.saturating_sub(gd.itable_unused as usize)
        } else {
            ipg
        };
        if used == 0 {
            continue;
        }
        fs.read_blocks(gd.inode_bitmap, 1, &mut bitmap)?;
        let per_chunk = (opt.itable_chunk / isz).max(1);
        let mut done = 0usize;
        while done < used {
            let n = per_chunk.min(used - done);
            table.resize(n * isz, 0);
            fs.read_at(&mut table, gd.inode_table * fs.block_size() as u64 + (done * isz) as u64)?;
            for i in 0..n {
                let idx = done + i;
                st.inodes_scanned += 1;
                if bitmap[idx / 8] & (1 << (idx % 8)) == 0 {
                    continue;
                }
                let ino = (g * ipg + idx + 1) as u32;
                let raw = &table[i * isz..(i + 1) * isz];
                let ind = inode::parse(raw, ino, fs.seed, verify);
                // Reserved inodes other than root (journal, resize, ...) are not namespace objects.
                if ino < sb.first_ino && ino != 2 {
                    continue;
                }
                if ind.links == 0 && ind.mode == 0 {
                    continue;
                }
                st.inodes_in_use += 1;
                if ind.csum_ok == Some(false) {
                    st.inode_csum_bad += 1;
                }
                match ind.file_type_char() {
                    'd' => {
                        st.dirs += 1;
                        if ind.flags & iflags::INDEX != 0 {
                            st.htree_dirs += 1;
                        }
                        if ind.flags & iflags::ENCRYPT != 0 {
                            st.encrypted_dirs += 1;
                        }
                        if ind.flags & iflags::CASEFOLD != 0 {
                            st.casefold_dirs += 1;
                        }
                        if ind.flags & iflags::INLINE_DATA != 0 {
                            st.inline_dirs += 1;
                            inline_raw.insert(ino, raw.to_vec());
                        }
                    }
                    'f' => st.files += 1,
                    'l' => st.symlinks += 1,
                    _ => st.other += 1,
                }
                inodes.insert(ino, ind);
            }
            done += n;
        }
    }
    st.pass1 = t1.elapsed();

    // Pass 2: directory blocks.
    let t2 = Instant::now();
    let mut entries: Vec<DirEntry> = Vec::with_capacity(inodes.len() + 16);
    let mut bad_dirs = Vec::new();
    let mut ms = MapStats::default();
    // (pblk, dir ino, lblk) for every directory data block.
    let mut work: Vec<(u64, u32, u32)> = Vec::new();
    let mut runs: Vec<Run> = Vec::new();
    let mut dotdot: HashMap<u32, u32> = HashMap::new();

    let mut dir_inos: Vec<u32> = inodes.values().filter(|i| i.is_dir()).map(|i| i.ino).collect();
    dir_inos.sort_unstable();
    for &dino in &dir_inos {
        let d = &inodes[&dino];
        let seed = verify.then(|| inode::inode_seed(fs.seed, d.ino, d.generation));
        if d.flags & iflags::INLINE_DATA != 0 {
            let raw = &inline_raw[&dino];
            // i_block: 4-byte parent inode, then dirents in the remaining 56 bytes.
            let parent = u32::from_le_bytes(d.i_block[0..4].try_into().unwrap());
            dotdot.insert(dino, parent);
            let mut emit = |e: dir::RawEntry| {
                if e.name != b"." && e.name != b".." {
                    entries.push(DirEntry {
                        parent: dino,
                        ino: e.ino,
                        file_type: e.file_type,
                        name: e.name.into(),
                    });
                }
            };
            let mut ok = dir::parse_entries(&d.i_block[4..], &mut emit).is_ok();
            if let Some(extra) = inode::inline_xattr_data(raw) {
                ok &= dir::parse_entries(extra, &mut emit).is_ok();
            }
            if !ok {
                st.dir_parse_errors += 1;
                bad_dirs.push(dino);
            }
            continue;
        }
        runs.clear();
        let r = if d.flags & iflags::EXTENTS != 0 {
            extent::map_extents(fs, &d.i_block, seed, &mut runs, &mut ms)
        } else {
            extent::map_blockmap(fs, &d.i_block, d.size, &mut runs, &mut ms)
        };
        if r.is_err() {
            st.dir_map_errors += 1;
            bad_dirs.push(dino);
            continue;
        }
        for run in &runs {
            for k in 0..run.len {
                work.push((run.pblk + k as u64, dino, run.lblk + k));
            }
        }
    }
    work.sort_unstable();
    st.dir_blocks = work.len() as u64;

    let bs = fs.block_size();
    let mut buf = Vec::new();
    let mut i = 0;
    let mut bad_set: std::collections::HashSet<u32> = std::collections::HashSet::new();
    while i < work.len() {
        // Coalesce physically consecutive blocks into a single read.
        let start = work[i].0;
        let mut j = i + 1;
        while j < work.len() && j - i < opt.max_run_blocks && work[j].0 == start + (j - i) as u64 {
            j += 1;
        }
        if fs.read_blocks(start, j - i, &mut buf).is_err() {
            for w in &work[i..j] {
                bad_set.insert(w.1);
            }
            i = j;
            continue;
        }
        for (k, &(_, dino, lblk)) in work[i..j].iter().enumerate() {
            let block = &buf[k * bs..(k + 1) * bs];
            let d = &inodes[&dino];
            let is_htree = d.flags & iflags::INDEX != 0;
            let seed = verify.then(|| inode::inode_seed(fs.seed, d.ino, d.generation));
            let (region, cs) = dir::leaf_region(block, lblk, is_htree, seed);
            st.dir_block_csum[cs as usize] += 1;
            if cs == BlockCsum::Bad {
                bad_set.insert(dino);
            }
            let r = dir::parse_entries(region, |e| {
                if e.name == b"." {
                    return;
                }
                if e.name == b".." {
                    dotdot.insert(dino, e.ino);
                    return;
                }
                entries.push(DirEntry {
                    parent: dino,
                    ino: e.ino,
                    file_type: e.file_type,
                    name: e.name.into(),
                });
            });
            if r.is_err() {
                st.dir_parse_errors += 1;
                bad_set.insert(dino);
            }
        }
        i = j;
    }
    bad_dirs.extend(bad_set);
    bad_dirs.sort_unstable();
    bad_dirs.dedup();

    // Cross-check: every subdirectory's ".." should name the directory that lists it.
    for e in &entries {
        if let Some(child) = inodes.get(&e.ino) {
            if child.is_dir() {
                if let Some(&p) = dotdot.get(&e.ino) {
                    if p != e.parent {
                        st.dotdot_mismatch += 1;
                    }
                }
            }
        }
    }
    st.pass2 = t2.elapsed();
    st.entries = entries.len() as u64;
    st.map = (ms.extent_blocks, ms.extent_csum_bad, ms.indirect_blocks);
    st.reads = fs.io.reads.load(Ordering::Relaxed);
    st.bytes_read = fs.io.bytes.load(Ordering::Relaxed);
    Ok(ScanResult { inodes, entries, stats: st, bad_dirs })
}

/// Rebuilds full paths, Everything-style, by walking parent links from the directory graph.
pub struct PathIndex {
    parent_of_dir: HashMap<u32, (u32, usize)>, // dir ino -> (parent ino, entry index)
}

impl PathIndex {
    pub fn new(res: &ScanResult) -> Self {
        let mut parent_of_dir = HashMap::new();
        for (idx, e) in res.entries.iter().enumerate() {
            if res.inodes.get(&e.ino).is_some_and(|i| i.is_dir()) {
                parent_of_dir.entry(e.ino).or_insert((e.parent, idx));
            }
        }
        PathIndex { parent_of_dir }
    }

    /// Path of directory `dir` relative to the root, e.g. `a/b`. `None` if unreachable.
    pub fn dir_path(&self, res: &ScanResult, mut dir: u32, out: &mut Vec<u8>) -> bool {
        let mut parts: Vec<&[u8]> = Vec::new();
        let mut guard = 0;
        while dir != 2 {
            let Some(&(p, idx)) = self.parent_of_dir.get(&dir) else {
                return false;
            };
            parts.push(&res.entries[idx].name);
            dir = p;
            guard += 1;
            if guard > 4096 {
                return false; // loop in a corrupt tree
            }
        }
        out.clear();
        for (k, p) in parts.iter().rev().enumerate() {
            if k > 0 {
                out.push(b'/');
            }
            out.extend_from_slice(p);
        }
        true
    }
}
