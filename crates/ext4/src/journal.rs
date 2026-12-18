//! jbd2 journal cursor: the ext4 stand-in for NTFS's USN journal.
//!
//! jbd2 is a *physical* journal: each committed transaction lists the filesystem
//! blocks it logged, in descriptor-block tags. A [`Cursor`] stores the position and
//! sequence number of the next transaction we haven't seen. [`Journal::walk`] follows
//! the log forward from there and returns every block number logged since.
//!
//! The indexer maps those blocks to inode-table blocks and so learns which inodes
//! (and therefore which directories) changed, without scanning anything else.
//!
//! Why this is safe on a live, mounted journal:
//! * Descriptor, commit and revoke blocks and the journal superblock are written
//!   through buffer heads on the block device, so a buffered read sees them coherently.
//!   The logged data copies are not coherent, but we never read those.
//! * Only *committed* transactions are consumed. An in-flight one is picked up next time.
//! * If the log has wrapped past the cursor (a sequence mismatch at the cursor that
//!   isn't "nothing new"), [`Walk::Gap`] tells the caller to fall back to a full sweep.

use crate::extent::{self, MapStats, Run};
use crate::fs::{feat, Fs};
use crate::inode;
use crate::par;
use crate::{Error, Result};

const MAGIC: u32 = 0xC03B_3998;
const BT_DESCRIPTOR: u32 = 1;
const BT_COMMIT: u32 = 2;
const BT_SB_V1: u32 = 3;
const BT_SB_V2: u32 = 4;
const BT_REVOKE: u32 = 5;

const INCOMPAT_64BIT: u32 = 0x2;
const INCOMPAT_CSUM_V2: u32 = 0x8;
const INCOMPAT_CSUM_V3: u32 = 0x10;
const INCOMPAT_FAST_COMMIT: u32 = 0x20;

const TAG_SAME_UUID: u32 = 0x2;
const TAG_LAST: u32 = 0x8;

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}

/// Next transaction to read: its journal block position and sequence number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub pos: u32,
    pub seq: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct JsbState {
    pub sequence: u32,
    pub start: u32,
    pub head: u32,
}

#[derive(Debug)]
pub enum Walk {
    /// No transaction committed since the cursor (the cursor may have been corrected).
    Unchanged(Cursor),
    /// The log no longer reaches back to the cursor: the caller must sweep.
    Gap,
    Changed { end: Cursor, txns: u32, blocks: Vec<u64> },
}

pub struct Journal {
    runs: Vec<Run>,
    pub maxlen: u32,
    pub first: u32,
    pub last: u32,
    pub incompat: u32,
    pub fast_commit: bool,
    bs: usize,
    tag_bytes: usize,
}

impl Journal {
    /// Opens the internal journal. `Ok(None)` if there is none (or it is external).
    pub fn open(fs: &Fs) -> Result<Option<Journal>> {
        let sb = &fs.sb;
        if sb.feature_compat & feat::COMPAT_HAS_JOURNAL == 0
            || sb.feature_incompat & feat::INCOMPAT_JOURNAL_DEV != 0
            || sb.journal_inum == 0
        {
            return Ok(None);
        }
        let ji = par::read_inodes(fs, &[sb.journal_inum], false)?
            .into_iter()
            .find_map(|(_, d)| d)
            .ok_or_else(|| Error::Corrupt("journal inode not allocated".into()))?;
        let mut runs = Vec::new();
        let mut ms = MapStats::default();
        if ji.inode.flags & inode::iflags::EXTENTS != 0 {
            extent::map_extents(fs, &ji.inode.i_block, None, &mut runs, &mut ms)?;
        } else {
            extent::map_blockmap(fs, &ji.inode.i_block, ji.inode.size, &mut runs, &mut ms)?;
        }
        runs.sort_unstable_by_key(|r| r.lblk);
        let mut j = Journal {
            runs,
            maxlen: 0,
            first: 0,
            last: 0,
            incompat: 0,
            fast_commit: false,
            bs: fs.block_size(),
            tag_bytes: 0,
        };
        let b = j.read(fs, 0)?;
        if be32(&b, 0) != MAGIC || !matches!(be32(&b, 4), BT_SB_V1 | BT_SB_V2) {
            return Err(Error::Corrupt("bad journal superblock".into()));
        }
        if be32(&b, 0x0C) as usize != j.bs {
            return Err(Error::Unsupported("journal block size differs from fs".into()));
        }
        j.maxlen = be32(&b, 0x10);
        j.first = be32(&b, 0x14);
        j.incompat = if be32(&b, 4) == BT_SB_V2 { be32(&b, 0x28) } else { 0 };
        j.fast_commit = j.incompat & INCOMPAT_FAST_COMMIT != 0;
        let nfc = if j.fast_commit {
            match be32(&b, 0x54) {
                0 => 256,
                n => n,
            }
        } else {
            0
        };
        j.last = j.maxlen.saturating_sub(nfc);
        j.tag_bytes = if j.incompat & INCOMPAT_CSUM_V3 != 0 {
            16
        } else {
            let mut sz = 12;
            if j.incompat & INCOMPAT_CSUM_V2 != 0 {
                sz += 2;
            }
            if j.incompat & INCOMPAT_64BIT == 0 {
                sz -= 4;
            }
            sz
        };
        if j.first == 0 || j.first >= j.last {
            return Err(Error::Corrupt("bad journal geometry".into()));
        }
        Ok(Some(j))
    }

    fn fsblk(&self, jb: u32) -> Option<u64> {
        let i = self.runs.partition_point(|r| r.lblk <= jb);
        let r = self.runs.get(i.checked_sub(1)?)?;
        (jb < r.lblk + r.len).then(|| r.pblk + (jb - r.lblk) as u64)
    }

    fn read(&self, fs: &Fs, jb: u32) -> Result<Vec<u8>> {
        let blk = self.fsblk(jb).ok_or_else(|| Error::Corrupt(format!("journal block {jb} unmapped")))?;
        fs.read_block(blk)
    }

    /// Re-reads the journal superblock's tail and sequence fields.
    pub fn state(&self, fs: &Fs) -> Result<JsbState> {
        let b = self.read(fs, 0)?;
        Ok(JsbState { sequence: be32(&b, 0x18), start: be32(&b, 0x1C), head: be32(&b, 0x58) })
    }

    fn advance(&self, pos: u32, n: u32) -> u32 {
        let span = self.last - self.first;
        self.first + (pos - self.first + n % span) % span
    }

    /// Returns (cursor after the last committed transaction, txns, blocks, first block matched).
    fn walk_raw(&self, fs: &Fs, from: Cursor, collect: bool) -> Result<(Cursor, u32, Vec<u64>, bool)> {
        let mut pos = from.pos;
        let mut seq = from.seq;
        let mut end = from;
        let mut pending: Vec<u64> = Vec::new();
        let mut blocks: Vec<u64> = Vec::new();
        let mut txns = 0u32;
        let mut started = false;
        let is64 = self.incompat & INCOMPAT_64BIT != 0;
        let v3 = self.incompat & INCOMPAT_CSUM_V3 != 0;
        let tail = if self.incompat & (INCOMPAT_CSUM_V2 | INCOMPAT_CSUM_V3) != 0 { 4 } else { 0 };
        let mut walked = 0u64;
        while walked <= self.maxlen as u64 {
            if pos < self.first || pos >= self.last {
                break;
            }
            let b = self.read(fs, pos)?;
            if be32(&b, 0) != MAGIC || be32(&b, 8) != seq {
                break;
            }
            match be32(&b, 4) {
                BT_DESCRIPTOR => {
                    let mut off = 12;
                    let lim = self.bs - tail;
                    let mut n = 0u32;
                    while off + self.tag_bytes <= lim {
                        let lo = be32(&b, off) as u64;
                        let (flags, hi) = if v3 {
                            (be32(&b, off + 4), be32(&b, off + 8) as u64)
                        } else {
                            (be16(&b, off + 6) as u32, if is64 { be32(&b, off + 8) as u64 } else { 0 })
                        };
                        if collect {
                            pending.push(lo | if is64 { hi << 32 } else { 0 });
                        }
                        n += 1;
                        off += self.tag_bytes;
                        if flags & TAG_SAME_UUID == 0 {
                            off += 16;
                        }
                        if flags & TAG_LAST != 0 {
                            break;
                        }
                    }
                    walked += 1 + n as u64;
                    pos = self.advance(pos, 1 + n);
                }
                BT_REVOKE => {
                    walked += 1;
                    pos = self.advance(pos, 1);
                }
                BT_COMMIT => {
                    blocks.append(&mut pending);
                    txns += 1;
                    seq = seq.wrapping_add(1);
                    walked += 1;
                    pos = self.advance(pos, 1);
                    end = Cursor { pos, seq };
                }
                _ => break,
            }
            started = true;
        }
        Ok((end, txns, blocks, started))
    }

    /// The cursor just after the newest committed transaction.
    pub fn head(&self, fs: &Fs) -> Result<Cursor> {
        let st = self.state(fs)?;
        if st.start == 0 {
            // Empty (fully checkpointed) journal: the next transaction starts at s_head,
            // or at s_first on kernels that don't record it.
            let pos = if st.head >= self.first && st.head < self.last { st.head } else { self.first };
            return Ok(Cursor { pos, seq: st.sequence });
        }
        Ok(self.walk_raw(fs, Cursor { pos: st.start, seq: st.sequence }, false)?.0)
    }

    /// Follows the log from `from`. See the module docs for the guarantees.
    pub fn walk(&self, fs: &Fs, from: Cursor) -> Result<Walk> {
        if from.pos < self.first || from.pos >= self.last {
            return Ok(Walk::Gap);
        }
        // The true end of the log, found from the journal superblock and the live
        // transactions. Those blocks are always current in the page cache.
        //
        // Blocks behind the log's tail are not: when the log wraps, jbd2 writes journal
        // *data* blocks straight to disk, so a position that once held a descriptor can
        // still show it in the cache after being overwritten. A walk from an old cursor
        // can then follow a chain of transactions that is no longer there. Such a chain
        // never arrives at the true end, so that is the test for trusting a walk.
        let head = self.head(fs)?;
        if head.seq == from.seq {
            return Ok(Walk::Unchanged(from));
        }
        let (end, txns, blocks, _) = self.walk_raw(fs, from, true)?;
        Ok(if txns > 0 && end.seq == head.seq { Walk::Changed { end, txns, blocks } } else { Walk::Gap })
    }
}
