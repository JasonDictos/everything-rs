//! On-disk inode decoding and checksum verification.

use crate::bytes::{le16, le32};
use crate::crc32c::crc32c;

pub mod iflags {
    pub const INDEX: u32 = 0x1000; // htree directory
    pub const ENCRYPT: u32 = 0x800;
    pub const HUGE_FILE: u32 = 0x40000;
    pub const EXTENTS: u32 = 0x80000;
    pub const EA_INODE: u32 = 0x200000;
    pub const INLINE_DATA: u32 = 0x10000000;
    pub const CASEFOLD: u32 = 0x40000000;
}

pub const S_IFMT: u16 = 0o170000;
pub const S_IFDIR: u16 = 0o040000;
pub const S_IFREG: u16 = 0o100000;
pub const S_IFLNK: u16 = 0o120000;

#[derive(Debug, Clone)]
pub struct Inode {
    pub ino: u32,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub links: u16,
    pub flags: u32,
    pub atime: i64,
    pub ctime: i64,
    pub mtime: i64,
    /// Nanosecond parts of ctime/mtime (0 on 128-byte inodes).
    pub ctime_ns: u32,
    pub mtime_ns: u32,
    pub crtime: Option<i64>,
    /// Creation time in nanoseconds since the epoch (`None` on 128-byte inodes).
    pub crtime_ns: Option<i64>,
    pub dtime: u32,
    pub generation: u32,
    pub extra_isize: u16,
    /// `i_block`: extent root, block map or inline data (60 bytes).
    pub i_block: [u8; 60],
    /// `None` when the filesystem has no metadata_csum.
    pub csum_ok: Option<bool>,
}

impl Inode {
    /// ctime as nanoseconds since the epoch.
    pub fn ctime_full(&self) -> i64 {
        self.ctime * 1_000_000_000 + self.ctime_ns as i64
    }
    /// mtime as nanoseconds since the epoch.
    pub fn mtime_full(&self) -> i64 {
        self.mtime * 1_000_000_000 + self.mtime_ns as i64
    }
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }
    pub fn file_type_char(&self) -> char {
        match self.mode & S_IFMT {
            S_IFDIR => 'd',
            S_IFREG => 'f',
            S_IFLNK => 'l',
            0o060000 => 'b',
            0o020000 => 'c',
            0o010000 => 'p',
            0o140000 => 's',
            _ => '?',
        }
    }
}

/// Decodes an ext4 timestamp: signed 32-bit seconds plus 2 epoch bits from `*_extra`.
fn ts(raw: &[u8], off: usize, extra_off: Option<usize>) -> i64 {
    let secs = le32(raw, off) as i32 as i64;
    match extra_off {
        Some(e) => secs + (((le32(raw, e) & 3) as i64) << 32),
        None => secs,
    }
}

/// Parses one inode record. `raw` is exactly `s_inode_size` bytes.
pub fn parse(raw: &[u8], ino: u32, fs_seed: u32, verify: bool) -> Inode {
    let isz = raw.len();
    let extra_isize = if isz > 128 { le16(raw, 0x80) } else { 0 };
    let extra_end = 128 + extra_isize as usize;
    let has = |field_end: usize| isz > 128 && extra_end >= field_end && extra_end <= isz;
    let mode = le16(raw, 0x00);
    let uid = le16(raw, 0x02) as u32 | ((le16(raw, 0x78) as u32) << 16);
    let gid = le16(raw, 0x18) as u32 | ((le16(raw, 0x7A) as u32) << 16);
    let size = le32(raw, 0x04) as u64 | ((le32(raw, 0x6C) as u64) << 32);
    let generation = le32(raw, 0x64);
    let mut i_block = [0u8; 60];
    i_block.copy_from_slice(&raw[0x28..0x28 + 60]);

    let csum_ok = verify.then(|| {
        let has_hi = has(0x84);
        let mut c = crc32c(fs_seed, &ino.to_le_bytes());
        c = crc32c(c, &generation.to_le_bytes());
        c = crc32c(c, &raw[..0x7C]);
        c = crc32c(c, &[0, 0]);
        if has_hi {
            c = crc32c(c, &raw[0x7E..0x82]);
            c = crc32c(c, &[0, 0]);
            c = crc32c(c, &raw[0x84..]);
        } else {
            c = crc32c(c, &raw[0x7E..]);
        }
        let stored_lo = le16(raw, 0x7C) as u32;
        if has_hi {
            let stored = stored_lo | ((le16(raw, 0x82) as u32) << 16);
            c == stored
        } else {
            (c & 0xFFFF) == stored_lo
        }
    });

    Inode {
        ino,
        mode,
        uid,
        gid,
        size,
        links: le16(raw, 0x1A),
        flags: le32(raw, 0x20),
        atime: ts(raw, 0x08, has(0x90).then_some(0x8C)),
        ctime: ts(raw, 0x0C, has(0x88).then_some(0x84)),
        mtime: ts(raw, 0x10, has(0x8C).then_some(0x88)),
        ctime_ns: if has(0x88) { le32(raw, 0x84) >> 2 } else { 0 },
        mtime_ns: if has(0x8C) { le32(raw, 0x88) >> 2 } else { 0 },
        crtime: has(0x98).then(|| ts(raw, 0x90, Some(0x94))),
        // The extra word holds the nanoseconds in its upper 30 bits.
        crtime_ns: has(0x98).then(|| ts(raw, 0x90, Some(0x94)) * 1_000_000_000 + (crate::bytes::le32(raw, 0x94) >> 2) as i64),
        dtime: le32(raw, 0x14),
        generation,
        extra_isize,
        i_block,
        csum_ok,
    }
}

/// Per-inode checksum seed, used for directory-block and extent-block checksums.
pub fn inode_seed(fs_seed: u32, ino: u32, generation: u32) -> u32 {
    crc32c(crc32c(fs_seed, &ino.to_le_bytes()), &generation.to_le_bytes())
}

/// Finds the in-inode `system.data` xattr value (the tail of an inline-data inode).
pub fn inline_xattr_data(raw: &[u8]) -> Option<&[u8]> {
    let isz = raw.len();
    if isz <= 128 {
        return None;
    }
    let start = 128 + le16(raw, 0x80) as usize;
    if start + 4 > isz || le32(raw, start) != 0xEA02_0000 {
        return None;
    }
    let entries = start + 4;
    let mut off = entries;
    while off + 16 <= isz {
        if le32(raw, off) == 0 {
            break;
        }
        let name_len = raw[off] as usize;
        let name_index = raw[off + 1];
        let value_offs = le16(raw, off + 2) as usize;
        let value_inum = le32(raw, off + 4);
        let value_size = le32(raw, off + 8) as usize;
        if off + 16 + name_len > isz {
            return None;
        }
        let name = &raw[off + 16..off + 16 + name_len];
        if name_index == 7 && name == b"data" && value_inum == 0 {
            let vs = entries + value_offs;
            return raw.get(vs..vs + value_size);
        }
        off += (16 + name_len + 3) & !3;
    }
    None
}
