//! Directory-entry parsing: linear blocks, htree blocks (read linearly), inline data.

use crate::bytes::{le16, le32};
use crate::crc32c::crc32c;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockCsum {
    /// No metadata_csum on this filesystem.
    NotChecked,
    Ok,
    Bad,
    /// htree interior/root block (has a dx_tail, not a dirent tail): not verified here.
    HtreeNode,
    /// metadata_csum is on but the block had no dirent tail.
    Missing,
}

pub struct RawEntry<'a> {
    pub ino: u32,
    pub file_type: u8,
    pub name: &'a [u8],
}

/// Walks the dirent records in `buf`. `.` and `..` are passed to the callback too.
pub fn parse_entries<'a>(buf: &'a [u8], mut f: impl FnMut(RawEntry<'a>)) -> Result<()> {
    let mut off = 0usize;
    while off + 8 <= buf.len() {
        let ino = le32(buf, off);
        let rec_len = le16(buf, off + 4) as usize;
        let name_len = buf[off + 6] as usize;
        let ftype = buf[off + 7];
        if rec_len < 8 || rec_len % 4 != 0 || off + rec_len > buf.len() || 8 + name_len > rec_len {
            return Err(Error::Corrupt(format!(
                "bad dirent at +{off}: rec_len={rec_len} name_len={name_len}"
            )));
        }
        if ino != 0 && name_len > 0 {
            f(RawEntry { ino, file_type: ftype, name: &buf[off + 8..off + 8 + name_len] });
        }
        off += rec_len;
    }
    Ok(())
}

/// Classifies and checksums one directory data block, returning the slice that holds
/// dirents (the tail excluded) and the checksum verdict.
pub fn leaf_region<'a>(
    block: &'a [u8],
    lblk: u32,
    is_htree: bool,
    dir_seed: Option<u32>,
) -> (&'a [u8], BlockCsum) {
    let bs = block.len();
    // htree interior node: one fake empty dirent spanning the whole block.
    if is_htree && le32(block, 0) == 0 && le16(block, 4) as usize == bs {
        return (&block[..0], BlockCsum::HtreeNode);
    }
    // htree root (lblk 0): "." then ".." whose rec_len swallows the dx_root data.
    let is_root = is_htree && lblk == 0;
    let Some(seed) = dir_seed else {
        return (block, BlockCsum::NotChecked);
    };
    if is_root {
        return (block, BlockCsum::HtreeNode);
    }
    let t = bs - 12;
    let has_tail = le32(block, t) == 0
        && le16(block, t + 4) == 12
        && block[t + 6] == 0
        && block[t + 7] == 0xDE;
    if !has_tail {
        return (block, BlockCsum::Missing);
    }
    let ok = crc32c(seed, &block[..t]) == le32(block, t + 8);
    (&block[..t], if ok { BlockCsum::Ok } else { BlockCsum::Bad })
}
