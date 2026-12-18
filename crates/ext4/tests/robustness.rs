//! Robustness tests: the parsers run as root on metadata that an attacker may shape (a
//! crafted image on a USB stick, say). Whatever the bytes, they must return an error or
//! a result, never panic, loop forever or allocate without bound.
//!
//! These are dependency-free randomized tests that run in a normal `cargo test`. The
//! mutation test needs `mkfs.ext4`; it is skipped when that isn't installed.

use ext4::fs::{Fs, Superblock};
use ext4::journal::{Cursor, Journal};
use ext4::{dir, inode, par};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// xorshift64*: reproducible, good enough to shake parsers.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
    /// Random bytes, biased towards the values parsers branch on.
    fn interesting(&mut self, n: usize) -> Vec<u8> {
        let mut v = self.bytes(n);
        for _ in 0..n / 8 {
            let at = self.below(n);
            v[at] = [0, 1, 0xff, 0x7f, 0x80, 8, 12, 16][self.below(8)];
        }
        v
    }
}

#[test]
fn directory_blocks_never_panic() {
    let mut r = Rng(0x5eed_0001);
    for round in 0..20_000 {
        let bs = [1024, 2048, 4096][round % 3];
        let mut block = r.interesting(bs);
        // Sometimes start from a plausible entry so the parser gets further in.
        if round % 2 == 0 {
            block[4..6].copy_from_slice(&((12 + r.below(bs)) as u16).to_le_bytes());
            block[6] = r.below(256) as u8;
        }
        let _ = dir::parse_entries(&block, |e| {
            assert!(e.name.len() <= 255);
        });
        for htree in [false, true] {
            let (region, _) = dir::leaf_region(&block, r.below(4) as u32, htree, Some(r.next() as u32));
            assert!(region.len() <= block.len());
            let _ = dir::parse_entries(region, |_| {});
        }
    }
}

#[test]
fn inodes_and_superblocks_never_panic() {
    let mut r = Rng(0x5eed_0002);
    for _ in 0..20_000 {
        let size = [128, 256, 512, 1024][r.below(4)];
        let raw = r.interesting(size);
        let ino = inode::parse(&raw, r.next() as u32, r.next() as u32, r.below(2) == 0);
        let _ = inode::inline_xattr_data(&raw);
        let _ = (ino.size, ino.crtime_ns);
        let sb = r.interesting(1024);
        let _ = Superblock::parse(&sb);
    }
}

fn mkfs() -> Option<PathBuf> {
    ["mkfs.ext4", "/sbin/mkfs.ext4", "/usr/sbin/mkfs.ext4"].iter().map(PathBuf::from).find(|p| Command::new(p).arg("-V").output().is_ok())
}

/// Builds a small ext4 image with a few hundred files, directories, an htree directory,
/// inline-data directories and a journal, using `mkfs.ext4 -d`.
fn make_image(dir: &Path, mkfs: &Path, extra: &[&str]) -> PathBuf {
    let src = dir.join("src");
    std::fs::create_dir_all(src.join("big")).unwrap();
    for i in 0..600 {
        std::fs::File::create(src.join("big").join(format!("file_with_a_longish_name_{i}"))).unwrap();
    }
    let mut p = src.clone();
    for i in 0..30 {
        p = p.join(format!("d{i}"));
    }
    std::fs::create_dir_all(&p).unwrap();
    for i in 0..50 {
        std::fs::create_dir_all(src.join(format!("small/s{i}"))).unwrap();
        std::fs::write(src.join(format!("small/s{i}/f")), b"x").unwrap();
    }
    let img = dir.join(format!("fs{}.img", extra.join("").replace(['^', '=', ' '], "_")));
    let f = std::fs::File::create(&img).unwrap();
    f.set_len(64 << 20).unwrap();
    let st = Command::new(mkfs).args(["-q", "-F", "-b", "1024", "-d"]).arg(&src).args(extra).arg(&img).status().unwrap();
    assert!(st.success(), "mkfs.ext4 failed");
    img
}

/// Reads everything the indexer reads: group descriptors, inode tables, directory
/// blocks (extents, block maps, htree, inline data), the journal from its tail.
fn read_everything(img: &Path) {
    let Ok(fs) = Fs::open(img) else { return };
    let Ok((dirs, _)) = par::scan_dir_inodes(&fs, true, 4) else { return };
    let _ = par::read_dirs(&fs, &dirs, true, 4);
    let logged: std::collections::HashSet<u64> = (0..2048).collect();
    for d in dirs.iter().take(64) {
        let _ = par::read_dir_blocks(&fs, d, true, &logged);
    }
    if let Ok(Some(j)) = Journal::open(&fs) {
        let _ = j.head(&fs);
        let _ = j.walk(&fs, Cursor { pos: 1, seq: 1 });
        let _ = j.walk(&fs, Cursor { pos: j.maxlen.saturating_sub(1), seq: 7 });
    }
}

#[test]
fn corrupted_images_never_panic() {
    let Some(mkfs) = mkfs() else {
        eprintln!("skip: mkfs.ext4 not installed");
        return;
    };
    let dir = std::env::temp_dir().join(format!("ext4-robustness-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let variants: [&[&str]; 3] = [&[], &["-O", "inline_data"], &["-O", "^extent,^64bit,^metadata_csum"]];
    let mut r = Rng(0x5eed_0003);
    for v in variants {
        let pristine = make_image(&dir, &mkfs, v);
        let original = std::fs::read(&pristine).unwrap();
        read_everything(&pristine);
        // Metadata lives at the front of this small image: corrupt bytes there, a few
        // at a time, and read everything back. Each round must finish quickly.
        let span = (4 << 20).min(original.len());
        let work = dir.join("mutant.img");
        for round in 0..150 {
            let mut img = original.clone();
            for _ in 0..1 + r.below(32) {
                let at = r.below(span);
                img[at] = match r.below(4) {
                    0 => 0,
                    1 => 0xff,
                    _ => r.next() as u8,
                };
            }
            // Now and then point a whole block at another one (a classic way to make
            // cycles and shared subtrees).
            if round % 5 == 0 {
                let (a, b) = (r.below(span / 1024) * 1024, r.below(span / 1024) * 1024);
                let blk = img[b..b + 1024].to_vec();
                img[a..a + 1024].copy_from_slice(&blk);
            }
            let mut f = std::fs::File::create(&work).unwrap();
            f.write_all(&img).unwrap();
            drop(f);
            let t = Instant::now();
            read_everything(&work);
            assert!(t.elapsed() < Duration::from_secs(20), "round {round}: reading a corrupt image took {:?}", t.elapsed());
        }
        // The image file must still be the pristine one (the reader never writes).
        let mut back = Vec::new();
        std::fs::File::open(&pristine).unwrap().read_to_end(&mut back).unwrap();
        assert!(back == original);
        let _ = std::fs::File::open(&pristine).unwrap().seek(SeekFrom::Start(0));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
