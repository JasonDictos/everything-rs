//! ZAP objects: the name → value tables behind directories and pool metadata.

use crate::dnode::Dnode;
use crate::pool::Pool;
use crate::{fmt_err, le16, le32, le64, Result};

const ZBT_LEAF: u64 = 1 << 63;
const ZBT_HEADER: u64 = (1 << 63) + 1;
const ZBT_MICRO: u64 = (1 << 63) + 3;
const LEAF_MAGIC: u32 = 0x02AB_1EAF;
const CHUNK: usize = 24;
const CHUNK_ENTRY: u8 = 252;
const CHAIN_END: u16 = 0xffff;

/// Calls `f(name, first value)` for every entry of a micro-ZAP block.
fn micro(blk: &[u8], f: &mut dyn FnMut(&[u8], u64)) {
    for e in blk[64..].chunks_exact(64) {
        let name = &e[14..64];
        if name[0] == 0 {
            continue;
        }
        let n = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        f(&name[..n], le64(e, 0));
    }
}

/// Calls `f` for every entry of one fat-ZAP leaf block. Returns false if `blk` isn't a leaf.
fn leaf(blk: &[u8], f: &mut dyn FnMut(&[u8], u64)) -> bool {
    if blk.len() < 4096 || le64(blk, 0) != ZBT_LEAF || le32(blk, 24) != LEAF_MAGIC {
        return false;
    }
    let hash_entries = blk.len() / 32;
    let base = 48 + 2 * hash_entries;
    let nchunks = (blk.len() - 2 * hash_entries) / CHUNK - 2;
    let chunk = |i: usize| -> Option<&[u8]> { (i < nchunks).then(|| &blk[base + i * CHUNK..base + (i + 1) * CHUNK]) };
    let mut name = Vec::with_capacity(256);
    for i in 0..nchunks {
        let e = &blk[base + i * CHUNK..base + (i + 1) * CHUNK];
        if e[0] != CHUNK_ENTRY {
            continue;
        }
        let (name_chunk, name_len) = (le16(e, 4), le16(e, 6) as usize);
        let (val_chunk, val_ints, val_len) = (le16(e, 8), le16(e, 10), e[1] as usize);
        // Names and values live in chains of 21-byte array chunks.
        name.clear();
        let mut c = name_chunk;
        let mut hops = 0;
        while c != CHAIN_END && name.len() < name_len && hops < 64 {
            let Some(a) = chunk(c as usize) else { break };
            let take = (name_len - name.len()).min(21);
            name.extend_from_slice(&a[1..1 + take]);
            c = le16(a, 22);
            hops += 1;
        }
        if name.last() == Some(&0) {
            name.pop();
        }
        // Integers in a leaf are stored big-endian.
        let mut v = 0u64;
        if val_ints >= 1 && (1..=8).contains(&val_len) {
            if let Some(a) = chunk(val_chunk as usize) {
                for &b in &a[1..1 + val_len] {
                    v = v << 8 | b as u64;
                }
            }
        }
        if !name.is_empty() {
            f(&name, v);
        }
    }
    true
}

/// What changed in a ZAP object since a transaction group.
#[derive(Default)]
pub struct Changed {
    /// Blocks rewritten since then. For each of them `f` was called with its current
    /// entries; an entry known from one of these blocks that wasn't reported is gone.
    pub blocks: Vec<u64>,
    /// Block ranges `[lo, hi)` freed since then: every entry known from them is gone.
    pub freed: Vec<(u64, u64)>,
}

/// Calls `f(name, value, block)` for the entries in the blocks of a ZAP object that
/// were written after `min_txg`. Blocks older than that are not read at all: this is
/// how a big directory that gained one file costs one block, not the whole table.
pub fn changed_entries(pool: &Pool, dn: &Dnode, min_txg: u64, mut f: impl FnMut(&[u8], u64, u64)) -> Result<Changed> {
    let mut out = Changed::default();
    if dn.nlevels() == 0 {
        return Ok(out);
    }
    let (blocks, holes) = dn.changed_blocks(pool, min_txg)?;
    out.freed = holes;
    for (id, bp) in &blocks {
        let b = pool.read_bp(bp)?;
        out.blocks.push(*id);
        if b.len() < 128 {
            return fmt_err("ZAP block too small");
        }
        // Block 0 is a whole micro-ZAP or a fat ZAP's header (which holds no entries: if
        // the object just grew from micro to fat, its entries moved to leaf blocks, all
        // of them new). Any other block is a leaf or part of the pointer table.
        if *id == 0 && le64(&b, 0) == ZBT_MICRO {
            micro(&b, &mut |n, v| f(n, v, 0));
        } else if *id != 0 {
            leaf(&b, &mut |n, v| f(n, v, *id));
        } else if le64(&b, 0) != ZBT_HEADER {
            return fmt_err(format!("unknown ZAP block type {:#x}", le64(&b, 0)));
        }
    }
    Ok(out)
}

/// Calls `f(name, value, block)` for every entry of a ZAP object, in no particular order.
pub fn entries(pool: &Pool, dn: &Dnode, mut f: impl FnMut(&[u8], u64, u64)) -> Result<()> {
    if dn.nlevels() == 0 {
        return Ok(());
    }
    let (blocks, _) = dn.changed_blocks(pool, 0)?;
    let Some((first_id, first_bp)) = blocks.first() else { return Ok(()) };
    if *first_id != 0 {
        return fmt_err("ZAP object without a first block");
    }
    let b0 = pool.read_bp(first_bp)?;
    if b0.len() < 128 {
        return fmt_err("ZAP block too small");
    }
    match le64(&b0, 0) {
        ZBT_MICRO => {
            micro(&b0, &mut |n, v| f(n, v, 0));
            Ok(())
        }
        ZBT_HEADER => {
            // Every block after the header is a leaf or part of the pointer table;
            // leaves identify themselves, so the pointer table isn't needed to list all.
            for (id, bp) in &blocks[1..] {
                leaf(&pool.read_bp(bp)?, &mut |n, v| f(n, v, *id));
            }
            Ok(())
        }
        t => fmt_err(format!("unknown ZAP block type {t:#x}")),
    }
}

pub fn lookup(pool: &Pool, dn: &Dnode, name: &str) -> Result<Option<u64>> {
    let mut found = None;
    entries(pool, dn, |n, v, _| {
        if n == name.as_bytes() {
            found = Some(v);
        }
    })?;
    Ok(found)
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
    }

    /// ZAP blocks come off disk: whatever they hold, listing them must not panic.
    #[test]
    fn random_zap_blocks_never_panic() {
        let mut r = Rng(0x5eed_00a1);
        for round in 0..20_000 {
            let bs = [512usize, 4096, 16384, 131072][round % 4];
            let mut b: Vec<u8> = (0..bs).map(|_| r.next() as u8).collect();
            match round % 3 {
                0 => b[..8].copy_from_slice(&ZBT_MICRO.to_le_bytes()),
                1 => {
                    b[..8].copy_from_slice(&ZBT_LEAF.to_le_bytes());
                    b[24..28].copy_from_slice(&LEAF_MAGIC.to_le_bytes());
                    // Chunk headers that look like entries, chaining to random chunks.
                    for i in 0..64 {
                        let at = 48 + bs / 16 + (r.next() as usize % (bs / 2));
                        if at + 24 < bs {
                            b[at] = if i % 2 == 0 { CHUNK_ENTRY } else { 251 };
                        }
                    }
                }
                _ => {}
            }
            micro(&b, &mut |n, _| assert!(n.len() <= 50));
            leaf(&b, &mut |n, _| assert!(n.len() <= u16::MAX as usize));
        }
    }
}
