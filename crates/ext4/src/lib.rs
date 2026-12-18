//! Read-only ext4 metadata parser for bulk filename enumeration.
//!
//! Reads the inode tables and directory blocks directly from a block device or image
//! instead of walking the tree with `getdents`, the ext4 equivalent of the MFT read
//! that makes Everything fast on NTFS. See `PLAN.md` §3.1.

pub mod bytes;
pub mod crc32c;
pub mod dir;
pub mod extent;
pub mod fs;
pub mod inode;
pub mod journal;
pub mod par;
pub mod scan;

pub use fs::Fs;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    NotExt4,
    Unsupported(String),
    Corrupt(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::NotExt4 => write!(f, "not an ext2/3/4 filesystem (bad magic)"),
            Error::Unsupported(s) => write!(f, "unsupported: {s}"),
            Error::Corrupt(s) => write!(f, "corrupt metadata: {s}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
