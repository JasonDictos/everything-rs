//! Superblock, group descriptors and the block-reading handle.

use crate::bytes::{le16, le32, le64};
use crate::crc32c::crc32c;
use crate::{Error, Result};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

pub mod feat {
    // compat
    pub const COMPAT_HAS_JOURNAL: u32 = 0x4;
    pub const COMPAT_DIR_INDEX: u32 = 0x20;
    pub const COMPAT_SPARSE_SUPER2: u32 = 0x200;
    pub const COMPAT_FAST_COMMIT: u32 = 0x400;
    pub const COMPAT_ORPHAN_FILE: u32 = 0x1000;
    // incompat
    pub const INCOMPAT_FILETYPE: u32 = 0x2;
    pub const INCOMPAT_RECOVER: u32 = 0x4;
    pub const INCOMPAT_JOURNAL_DEV: u32 = 0x8;
    pub const INCOMPAT_META_BG: u32 = 0x10;
    pub const INCOMPAT_EXTENTS: u32 = 0x40;
    pub const INCOMPAT_64BIT: u32 = 0x80;
    pub const INCOMPAT_MMP: u32 = 0x100;
    pub const INCOMPAT_FLEX_BG: u32 = 0x200;
    pub const INCOMPAT_EA_INODE: u32 = 0x400;
    pub const INCOMPAT_DIRDATA: u32 = 0x1000;
    pub const INCOMPAT_CSUM_SEED: u32 = 0x2000;
    pub const INCOMPAT_LARGEDIR: u32 = 0x4000;
    pub const INCOMPAT_INLINE_DATA: u32 = 0x8000;
    pub const INCOMPAT_ENCRYPT: u32 = 0x10000;
    pub const INCOMPAT_CASEFOLD: u32 = 0x20000;
    /// Everything this parser understands well enough to enumerate names correctly.
    pub const INCOMPAT_SUPPORTED: u32 = INCOMPAT_FILETYPE
        | INCOMPAT_RECOVER
        | INCOMPAT_META_BG
        | INCOMPAT_EXTENTS
        | INCOMPAT_64BIT
        | INCOMPAT_MMP
        | INCOMPAT_FLEX_BG
        | INCOMPAT_EA_INODE
        | INCOMPAT_CSUM_SEED
        | INCOMPAT_LARGEDIR
        | INCOMPAT_INLINE_DATA
        | INCOMPAT_ENCRYPT
        | INCOMPAT_CASEFOLD;
    // ro_compat
    pub const RO_SPARSE_SUPER: u32 = 0x1;
    pub const RO_LARGE_FILE: u32 = 0x2;
    pub const RO_HUGE_FILE: u32 = 0x8;
    pub const RO_GDT_CSUM: u32 = 0x10;
    pub const RO_DIR_NLINK: u32 = 0x20;
    pub const RO_EXTRA_ISIZE: u32 = 0x40;
    pub const RO_QUOTA: u32 = 0x100;
    pub const RO_BIGALLOC: u32 = 0x200;
    pub const RO_METADATA_CSUM: u32 = 0x400;
    pub const RO_ORPHAN_PRESENT: u32 = 0x10000;

    pub fn names(compat: u32, incompat: u32, ro: u32) -> Vec<&'static str> {
        let table: &[(u32, u32, &str)] = &[
            (0, COMPAT_HAS_JOURNAL, "has_journal"),
            (0, COMPAT_DIR_INDEX, "dir_index"),
            (0, COMPAT_SPARSE_SUPER2, "sparse_super2"),
            (0, COMPAT_FAST_COMMIT, "fast_commit"),
            (0, COMPAT_ORPHAN_FILE, "orphan_file"),
            (1, INCOMPAT_FILETYPE, "filetype"),
            (1, INCOMPAT_RECOVER, "needs_recovery"),
            (1, INCOMPAT_JOURNAL_DEV, "journal_dev"),
            (1, INCOMPAT_META_BG, "meta_bg"),
            (1, INCOMPAT_EXTENTS, "extent"),
            (1, INCOMPAT_64BIT, "64bit"),
            (1, INCOMPAT_MMP, "mmp"),
            (1, INCOMPAT_FLEX_BG, "flex_bg"),
            (1, INCOMPAT_EA_INODE, "ea_inode"),
            (1, INCOMPAT_DIRDATA, "dirdata"),
            (1, INCOMPAT_CSUM_SEED, "metadata_csum_seed"),
            (1, INCOMPAT_LARGEDIR, "large_dir"),
            (1, INCOMPAT_INLINE_DATA, "inline_data"),
            (1, INCOMPAT_ENCRYPT, "encrypt"),
            (1, INCOMPAT_CASEFOLD, "casefold"),
            (2, RO_SPARSE_SUPER, "sparse_super"),
            (2, RO_LARGE_FILE, "large_file"),
            (2, RO_HUGE_FILE, "huge_file"),
            (2, RO_GDT_CSUM, "uninit_bg"),
            (2, RO_DIR_NLINK, "dir_nlink"),
            (2, RO_EXTRA_ISIZE, "extra_isize"),
            (2, RO_QUOTA, "quota"),
            (2, RO_BIGALLOC, "bigalloc"),
            (2, RO_METADATA_CSUM, "metadata_csum"),
            (2, RO_ORPHAN_PRESENT, "orphan_present"),
        ];
        table
            .iter()
            .filter(|(k, bit, _)| match k {
                0 => compat & bit != 0,
                1 => incompat & bit != 0,
                _ => ro & bit != 0,
            })
            .map(|(_, _, n)| *n)
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct Superblock {
    pub inodes_count: u32,
    pub blocks_count: u64,
    pub first_data_block: u32,
    pub block_size: u32,
    pub blocks_per_group: u32,
    pub inodes_per_group: u32,
    pub mtime: u32,
    pub wtime: u32,
    pub mnt_count: u16,
    /// Time of the last fsck (`s_lastcheck`); fsck also resets `mnt_count`.
    pub lastcheck: u32,
    pub state: u16,
    pub rev_level: u32,
    pub first_ino: u32,
    pub inode_size: u16,
    pub feature_compat: u32,
    pub feature_incompat: u32,
    pub feature_ro_compat: u32,
    pub uuid: [u8; 16],
    pub volume_name: String,
    pub journal_inum: u32,
    pub desc_size: u16,
    pub first_meta_bg: u32,
    pub log_groups_per_flex: u8,
    pub kbytes_written: u64,
    pub checksum_seed: u32,
    pub encoding: u16,
    pub sb_checksum_ok: Option<bool>,
}

impl Superblock {
    pub fn parse(b: &[u8]) -> Result<Self> {
        if b.len() < 1024 {
            return Err(Error::Corrupt("short superblock".into()));
        }
        if le16(b, 0x38) != 0xEF53 {
            return Err(Error::NotExt4);
        }
        let log_bs = le32(b, 0x18);
        if log_bs > 6 {
            return Err(Error::Corrupt(format!("s_log_block_size {log_bs}")));
        }
        let incompat = le32(b, 0x60);
        let ro = le32(b, 0x64);
        let rev = le32(b, 0x4C);
        let is64 = incompat & feat::INCOMPAT_64BIT != 0;
        let mut blocks_count = le32(b, 0x04) as u64;
        if is64 {
            blocks_count |= (le32(b, 0x150) as u64) << 32;
        }
        let inode_size = if rev == 0 { 128 } else { le16(b, 0x58) };
        let desc_size = if is64 { le16(b, 0xFE).max(32) } else { 32 };
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&b[0x68..0x78]);
        let vn = &b[0x78..0x88];
        let vn_end = vn.iter().position(|&c| c == 0).unwrap_or(16);
        let sb_checksum_ok = if ro & feat::RO_METADATA_CSUM != 0 {
            Some(crc32c(!0, &b[..0x3FC]) == le32(b, 0x3FC))
        } else {
            None
        };
        let sb = Superblock {
            inodes_count: le32(b, 0x00),
            blocks_count,
            first_data_block: le32(b, 0x14),
            block_size: 1024 << log_bs,
            blocks_per_group: le32(b, 0x20),
            inodes_per_group: le32(b, 0x28),
            mtime: le32(b, 0x2C),
            wtime: le32(b, 0x30),
            mnt_count: le16(b, 0x34),
            lastcheck: le32(b, 0x40),
            state: le16(b, 0x3A),
            rev_level: rev,
            first_ino: if rev == 0 { 11 } else { le32(b, 0x54) },
            inode_size,
            feature_compat: le32(b, 0x5C),
            feature_incompat: incompat,
            feature_ro_compat: ro,
            uuid,
            volume_name: String::from_utf8_lossy(&vn[..vn_end]).into_owned(),
            journal_inum: le32(b, 0xE0),
            desc_size,
            first_meta_bg: le32(b, 0x104),
            log_groups_per_flex: b[0x174],
            kbytes_written: le64(b, 0x178),
            checksum_seed: le32(b, 0x270),
            encoding: le16(b, 0x27C),
            sb_checksum_ok,
        };
        if sb.inodes_per_group == 0
            || sb.blocks_per_group == 0
            || sb.inode_size < 128
            || !sb.inode_size.is_power_of_two()
            || sb.inode_size as u32 > sb.block_size
        {
            return Err(Error::Corrupt("bad geometry".into()));
        }
        Ok(sb)
    }

    pub fn has_csum(&self) -> bool {
        self.feature_ro_compat & feat::RO_METADATA_CSUM != 0
    }
    pub fn group_count(&self) -> u32 {
        let data = self.blocks_count - self.first_data_block as u64;
        data.div_ceil(self.blocks_per_group as u64) as u32
    }
    /// Seed used by every per-object metadata checksum.
    pub fn csum_seed(&self) -> u32 {
        if self.feature_incompat & feat::INCOMPAT_CSUM_SEED != 0 {
            self.checksum_seed
        } else {
            crc32c(!0, &self.uuid)
        }
    }
    pub fn uuid_string(&self) -> String {
        let u = &self.uuid;
        format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7], u[8], u[9], u[10], u[11], u[12], u[13], u[14], u[15]
        )
    }
    fn group_has_super(&self, g: u32) -> bool {
        if g == 0 {
            return true;
        }
        if self.feature_ro_compat & feat::RO_SPARSE_SUPER == 0 {
            return true;
        }
        if g == 1 {
            return true;
        }
        for base in [3u32, 5, 7] {
            let mut p = base;
            while p < g {
                p = match p.checked_mul(base) {
                    Some(v) => v,
                    None => break,
                };
            }
            if p == g {
                return true;
            }
        }
        false
    }
    fn group_first_block(&self, g: u32) -> u64 {
        self.first_data_block as u64 + g as u64 * self.blocks_per_group as u64
    }
}

pub mod bgflags {
    pub const INODE_UNINIT: u16 = 0x1;
    pub const BLOCK_UNINIT: u16 = 0x2;
    pub const ITABLE_ZEROED: u16 = 0x4;
}

#[derive(Debug, Clone, Copy)]
pub struct GroupDesc {
    pub inode_bitmap: u64,
    pub inode_table: u64,
    pub free_inodes: u32,
    pub used_dirs: u32,
    pub flags: u16,
    pub itable_unused: u32,
}

impl GroupDesc {
    fn parse(b: &[u8], is64: bool) -> Self {
        let hi = |lo: u32, off: usize| -> u64 {
            if is64 && b.len() >= 64 {
                lo as u64 | ((le32(b, off) as u64) << 32)
            } else {
                lo as u64
            }
        };
        let hi16 = |lo: u16, off: usize| -> u32 {
            if is64 && b.len() >= 64 {
                lo as u32 | ((le16(b, off) as u32) << 16)
            } else {
                lo as u32
            }
        };
        GroupDesc {
            inode_bitmap: hi(le32(b, 0x04), 0x24),
            inode_table: hi(le32(b, 0x08), 0x28),
            free_inodes: hi16(le16(b, 0x0E), 0x2E),
            used_dirs: hi16(le16(b, 0x10), 0x30),
            flags: le16(b, 0x12),
            itable_unused: hi16(le16(b, 0x1C), 0x32),
        }
    }
}

/// I/O counters, so the scanner can report how much it actually read.
#[derive(Default, Debug)]
pub struct IoStats {
    pub reads: AtomicU64,
    pub bytes: AtomicU64,
}

pub struct Fs {
    file: File,
    pub sb: Superblock,
    pub groups: Vec<GroupDesc>,
    /// `(first inode-table block, group)` sorted by block: which group a block's inodes
    /// belong to.
    pub itables: Vec<(u64, u32)>,
    pub seed: u32,
    pub io: IoStats,
    pub dev_size: u64,
}

impl Fs {
    /// Opens a block device or image read-only with **buffered** I/O, so reads of a
    /// mounted device go through the same page cache ext4 keeps its metadata in.
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let dev_size = {
            use std::io::{Seek, SeekFrom};
            let mut f = &file;
            f.seek(SeekFrom::End(0))?
        };
        let mut sbuf = vec![0u8; 1024];
        file.read_exact_at(&mut sbuf, 1024)?;
        let sb = Superblock::parse(&sbuf)?;
        let unsupported = sb.feature_incompat & !feat::INCOMPAT_SUPPORTED;
        if unsupported != 0 {
            return Err(Error::Unsupported(format!(
                "incompat features 0x{unsupported:x}"
            )));
        }
        let seed = sb.csum_seed();
        let mut fs = Fs { file, sb, groups: Vec::new(), itables: Vec::new(), seed, io: IoStats::default(), dev_size };
        fs.io.reads.fetch_add(1, Ordering::Relaxed);
        fs.io.bytes.fetch_add(1024, Ordering::Relaxed);
        fs.reload_groups()?;
        Ok(fs)
    }

    /// Re-reads every group descriptor. Needed before scanning all groups (their
    /// "unused inodes" counts and flags change as the filesystem is used).
    pub fn reload_groups(&mut self) -> Result<()> {
        self.groups = self.read_group_descs()?;
        self.itables = self.groups.iter().enumerate().map(|(g, gd)| (gd.inode_table, g as u32)).collect();
        self.itables.sort_unstable();
        Ok(())
    }

    /// Re-reads the superblock, cheaply: the group descriptors are kept (a 15 TB
    /// filesystem has over 100,000 of them) unless the filesystem was resized. Use
    /// [`Self::fresh_group`] for a group whose current flags matter.
    pub fn refresh(&mut self) -> Result<()> {
        let mut sbuf = vec![0u8; 1024];
        self.read_at(&mut sbuf, 1024)?;
        let sb = Superblock::parse(&sbuf)?;
        let resized = sb.blocks_count != self.sb.blocks_count || sb.inodes_count != self.sb.inodes_count || sb.uuid != self.sb.uuid;
        self.seed = sb.csum_seed();
        self.sb = sb;
        if resized {
            self.reload_groups()?;
        }
        Ok(())
    }

    /// The block that holds group `g`'s descriptor, and the descriptor's offset in it.
    fn group_desc_location(&self, g: u32) -> (u64, usize) {
        let sb = &self.sb;
        let ds = sb.desc_size as usize;
        let per_block = (self.block_size() / ds) as u32;
        let db = g / per_block;
        let meta_bg = sb.feature_incompat & feat::INCOMPAT_META_BG != 0;
        let blk = if !meta_bg || db < sb.first_meta_bg {
            sb.first_data_block as u64 + 1 + db as u64
        } else {
            let first_g = db * per_block;
            sb.group_first_block(first_g) + sb.group_has_super(first_g) as u64
        };
        (blk, (g % per_block) as usize * ds)
    }

    /// Group `g`'s descriptor as it is on disk now.
    pub fn fresh_group(&self, g: u32) -> Result<GroupDesc> {
        let (blk, off) = self.group_desc_location(g);
        let b = self.read_block(blk)?;
        let ds = self.sb.desc_size as usize;
        Ok(GroupDesc::parse(&b[off..off + ds], self.sb.feature_incompat & feat::INCOMPAT_64BIT != 0))
    }

    pub fn block_size(&self) -> usize {
        self.sb.block_size as usize
    }

    pub fn read_at(&self, buf: &mut [u8], off: u64) -> Result<()> {
        self.io.reads.fetch_add(1, Ordering::Relaxed);
        self.io.bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
        self.file.read_exact_at(buf, off)?;
        Ok(())
    }

    pub fn read_blocks(&self, blk: u64, count: usize, buf: &mut Vec<u8>) -> Result<()> {
        let bs = self.block_size();
        if blk.checked_add(count as u64).map_or(true, |e| e > self.sb.blocks_count) {
            return Err(Error::Corrupt(format!("block {blk}+{count} beyond fs end")));
        }
        buf.resize(bs * count, 0);
        self.read_at(buf, blk * bs as u64)
    }

    pub fn read_block(&self, blk: u64) -> Result<Vec<u8>> {
        let mut v = Vec::new();
        self.read_blocks(blk, 1, &mut v)?;
        Ok(v)
    }

    fn read_group_descs(&self) -> Result<Vec<GroupDesc>> {
        let sb = &self.sb;
        let n = sb.group_count();
        let ds = sb.desc_size as usize;
        let bs = self.block_size();
        let per_block = (bs / ds) as u32;
        let is64 = sb.feature_incompat & feat::INCOMPAT_64BIT != 0;
        let meta_bg = sb.feature_incompat & feat::INCOMPAT_META_BG != 0;
        let mut out = Vec::with_capacity(n as usize);
        let total_blocks = n.div_ceil(per_block);
        // Without meta_bg the table is contiguous after the primary superblock: one read.
        let mut contiguous: Option<Vec<u8>> = None;
        if !meta_bg || sb.first_meta_bg >= total_blocks {
            let mut v = Vec::new();
            self.read_blocks(sb.first_data_block as u64 + 1, total_blocks as usize, &mut v)?;
            contiguous = Some(v);
        }
        let mut cache: Option<(u64, Vec<u8>)> = None;
        for g in 0..n {
            let db = g / per_block; // descriptor block index
            let within = (g % per_block) as usize * ds;
            let raw: &[u8] = if let Some(v) = &contiguous {
                let off = db as usize * bs + within;
                &v[off..off + ds]
            } else {
                let blk = if db < sb.first_meta_bg {
                    sb.first_data_block as u64 + 1 + db as u64
                } else {
                    let first_g = db * per_block;
                    sb.group_first_block(first_g) + sb.group_has_super(first_g) as u64
                };
                if cache.as_ref().map(|c| c.0) != Some(blk) {
                    cache = Some((blk, self.read_block(blk)?));
                }
                let c = &cache.as_ref().unwrap().1;
                &c[within..within + ds]
            };
            out.push(GroupDesc::parse(raw, is64));
        }
        Ok(out)
    }
}
