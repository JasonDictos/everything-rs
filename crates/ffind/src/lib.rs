//! ffind: instant file-name search for Linux.
//!
//! ext2/3/4 filesystems are indexed from raw metadata into an on-disk database (an
//! mmap'ed base plus an append-only change log) kept current through a cursor on the
//! jbd2 journal. Everything else is walked in parallel, like `find`.

pub mod glob;
pub mod index;
pub mod mounts;
pub mod nudge;
pub mod out;
pub mod walk;
pub mod zindex;
pub mod bindex;
