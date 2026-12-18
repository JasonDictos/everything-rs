//! Read-only OpenZFS on-disk format reader, built for one job: enumerating a dataset's
//! directory tree straight from the pool's devices, and finding what changed since a
//! given transaction group (txg) by pruning on block birth times.
//!
//! ZFS is copy-on-write: everything reachable from a committed uberblock is immutable
//! and checksummed, so a reader can follow a live pool without locks. A block that was
//! freed and reused underneath us fails its checksum ([`Error::Stale`]); the caller then
//! starts again from a newer uberblock.

pub mod bp;
pub mod cksum;
pub mod compress;
pub mod dnode;
pub mod dsl;
pub mod nvlist;
pub mod pool;
pub mod scan;
pub mod zap;

use std::fmt;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// The data doesn't parse as ZFS (or belongs to a layout we don't know).
    Format(String),
    /// A feature this reader doesn't implement (gang blocks, encryption, zstd, ...).
    Unsupported(String),
    /// A block failed its checksum: most likely freed and rewritten since our uberblock.
    Stale,
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Format(s) => write!(f, "bad ZFS data: {s}"),
            Error::Unsupported(s) => write!(f, "unsupported: {s}"),
            Error::Stale => write!(f, "block changed underneath the reader (checksum mismatch)"),
        }
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub(crate) fn fmt_err<T>(s: impl Into<String>) -> Result<T> {
    Err(Error::Format(s.into()))
}

#[inline]
pub(crate) fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
#[inline]
pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
#[inline]
pub(crate) fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}

pub fn default_threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(32)
}
