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

/// Calls `f(name, value)` for every entry of a ZAP object, in no particular order.
pub fn entries(pool: &Pool, dn: &Dnode, mut f: impl FnMut(&[u8], u64)) -> Result<()> {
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
            micro(&b0, &mut f);
            Ok(())
        }
        ZBT_HEADER => {
            // Every block after the header is a leaf or part of the pointer table;
            // leaves identify themselves, so the pointer table isn't needed to list all.
            for (_, bp) in &blocks[1..] {
                leaf(&pool.read_bp(bp)?, &mut f);
            }
            Ok(())
        }
        t => fmt_err(format!("unknown ZAP block type {t:#x}")),
    }
}

pub fn lookup(pool: &Pool, dn: &Dnode, name: &str) -> Result<Option<u64>> {
    let mut found = None;
    entries(pool, dn, |n, v| {
        if n == name.as_bytes() {
            found = Some(v);
        }
    })?;
    Ok(found)
}
