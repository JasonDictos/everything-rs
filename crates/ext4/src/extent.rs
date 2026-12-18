//! Logical-to-physical block mapping: extent trees and legacy indirect block maps.

use crate::bytes::{le16, le32};
use crate::crc32c::crc32c;
use crate::fs::Fs;
use crate::{Error, Result};

/// A contiguous run: logical block `lblk` maps to physical `pblk` for `len` blocks.
#[derive(Debug, Clone, Copy)]
pub struct Run {
    pub lblk: u32,
    pub pblk: u64,
    pub len: u32,
}

#[derive(Default, Debug)]
pub struct MapStats {
    pub extent_blocks: u64,
    pub extent_csum_bad: u64,
    pub indirect_blocks: u64,
}

const EXT_MAGIC: u16 = 0xF30A;
const MAX_DEPTH: u16 = 5;
/// Most extent-tree blocks one inode may make us read. A real directory needs a handful;
/// this only stops crafted trees (e.g. many index entries pointing at one subtree).
const MAX_TREE_BLOCKS: usize = 1 << 16;

/// Walks an extent tree rooted in `i_block`. Uninitialised extents are skipped: they
/// read as zeros and hold no directory entries.
pub fn map_extents(
    fs: &Fs,
    i_block: &[u8; 60],
    ino_seed: Option<u32>,
    out: &mut Vec<Run>,
    st: &mut MapStats,
) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    walk_node(fs, i_block, MAX_DEPTH + 1, ino_seed, out, st, &mut seen)
}

fn walk_node(
    fs: &Fs,
    node: &[u8],
    parent_depth: u16,
    seed: Option<u32>,
    out: &mut Vec<Run>,
    st: &mut MapStats,
    seen: &mut std::collections::HashSet<u64>,
) -> Result<()> {
    if node.len() < 12 || le16(node, 0) != EXT_MAGIC {
        return Err(Error::Corrupt("bad extent header magic".into()));
    }
    let entries = le16(node, 2) as usize;
    let max = le16(node, 4) as usize;
    let depth = le16(node, 6);
    if depth >= parent_depth || entries > max || 12 + max * 12 > node.len() {
        return Err(Error::Corrupt("bad extent header".into()));
    }
    for i in 0..entries {
        let e = &node[12 + i * 12..24 + i * 12];
        if depth == 0 {
            let lblk = le32(e, 0);
            let raw_len = le16(e, 4) as u32;
            let pblk = ((le16(e, 6) as u64) << 32) | le32(e, 8) as u64;
            if raw_len > 32768 {
                continue; // uninitialised extent
            }
            if raw_len == 0 {
                continue;
            }
            out.push(Run { lblk, pblk, len: raw_len });
        } else {
            let leaf = ((le16(e, 8) as u64) << 32) | le32(e, 4) as u64;
            // Each tree block is visited once: a tree is not a graph.
            if !seen.insert(leaf) || seen.len() > MAX_TREE_BLOCKS {
                return Err(Error::Corrupt("extent tree revisits a block or is implausibly large".into()));
            }
            let csum_ok = |blk: &[u8]| -> bool {
                let Some(seed) = seed else { return true };
                let tail = 12 + le16(blk, 4) as usize * 12;
                tail + 4 > blk.len() || crc32c(seed, &blk[..tail]) == le32(blk, tail)
            };
            let mut blk = fs.read_block(leaf)?;
            st.extent_blocks += 1;
            if !csum_ok(&blk) {
                // Possibly caught mid-update: read once more, then give up on it (the
                // caller then lists the directory through the mount instead).
                blk = fs.read_block(leaf)?;
                if !csum_ok(&blk) {
                    st.extent_csum_bad += 1;
                    return Err(Error::Corrupt("extent block fails its checksum".into()));
                }
            }
            walk_node(fs, &blk, depth, seed, out, st, seen)?;
        }
    }
    Ok(())
}

/// Legacy ext2/3 block map: 12 direct, then single/double/triple indirect.
pub fn map_blockmap(
    fs: &Fs,
    i_block: &[u8; 60],
    size: u64,
    out: &mut Vec<Run>,
    st: &mut MapStats,
) -> Result<()> {
    let bs = fs.block_size() as u64;
    let nblocks = size.div_ceil(bs).min(u32::MAX as u64) as u32;
    let mut lblk = 0u32;
    let push = |out: &mut Vec<Run>, lblk: u32, pblk: u64| {
        if pblk == 0 {
            return; // hole
        }
        if let Some(last) = out.last_mut() {
            if last.lblk + last.len == lblk && last.pblk + last.len as u64 == pblk {
                last.len += 1;
                return;
            }
        }
        out.push(Run { lblk, pblk, len: 1 });
    };
    for i in 0..12 {
        if lblk >= nblocks {
            return Ok(());
        }
        push(out, lblk, le32(i_block, i * 4) as u64);
        lblk += 1;
    }
    for (level, slot) in [(1u32, 12usize), (2, 13), (3, 14)] {
        if lblk >= nblocks {
            return Ok(());
        }
        let ptr = le32(i_block, slot * 4) as u64;
        indirect(fs, ptr, level, nblocks, &mut lblk, out, st, &push)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn indirect(
    fs: &Fs,
    ptr: u64,
    level: u32,
    nblocks: u32,
    lblk: &mut u32,
    out: &mut Vec<Run>,
    st: &mut MapStats,
    push: &dyn Fn(&mut Vec<Run>, u32, u64),
) -> Result<()> {
    let per = (fs.block_size() / 4) as u64;
    let span = per.pow(level - 1);
    if ptr == 0 {
        // A hole covering this whole subtree.
        *lblk = (*lblk as u64 + per * span).min(nblocks as u64) as u32;
        return Ok(());
    }
    let blk = fs.read_block(ptr)?;
    st.indirect_blocks += 1;
    for i in 0..per as usize {
        if *lblk >= nblocks {
            break;
        }
        let p = le32(&blk, i * 4) as u64;
        if level == 1 {
            push(out, *lblk, p);
            *lblk += 1;
        } else {
            indirect(fs, p, level - 1, nblocks, lblk, out, st, push)?;
        }
    }
    Ok(())
}
