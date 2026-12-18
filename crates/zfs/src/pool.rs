//! Pool discovery (vdev labels), uberblock selection, and block reads.

use crate::bp::{Bp, Dva};
use crate::nvlist::{self, NvList};
use crate::{cksum, compress, fmt_err, le64, Error, Result};
use std::fs::File;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const LABEL_SIZE: u64 = 256 << 10;
/// Space before the allocatable area of every leaf: two labels and the boot block.
const DATA_START: u64 = 4 << 20;
const UB_MAGIC: u64 = 0x00ba_b10c;
const ECK_MAGIC: u64 = 0x0210_da7a_b10c_7a11;

pub struct Leaf {
    pub path: PathBuf,
    file: File,
    direct: bool,
}

impl Leaf {
    /// Opens with O_DIRECT where possible: ZFS writes its disks below the block-device
    /// page cache, so buffered reads of a live pool would return stale blocks.
    pub fn open(path: &Path) -> std::io::Result<Leaf> {
        match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECT).open(path) {
            Ok(file) => Ok(Leaf { path: path.into(), file, direct: true }),
            Err(_) => Ok(Leaf { path: path.into(), file: File::open(path)?, direct: false }),
        }
    }

    pub fn read(&self, off: u64, len: usize) -> std::io::Result<Vec<u8>> {
        if !self.direct {
            let mut v = vec![0u8; len];
            self.file.read_exact_at(&mut v, off)?;
            return Ok(v);
        }
        const A: usize = 4096;
        let start = off & !(A as u64 - 1);
        let pre = (off - start) as usize;
        let span = (pre + len).div_ceil(A) * A;
        let mut raw = vec![0u8; span + A];
        let shift = raw.as_ptr().align_offset(A);
        let buf = &mut raw[shift..shift + span];
        let mut got = 0;
        while got < pre + len {
            match self.file.read_at(&mut buf[got..], start + got as u64) {
                Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(buf[pre..pre + len].to_vec())
    }
}

pub enum Kind {
    /// A single disk or file.
    Disk,
    Mirror,
    Raidz { nparity: usize },
}

/// A top-level vdev: what the vdev number in a DVA refers to.
pub struct Top {
    pub kind: Kind,
    pub ashift: u32,
    pub children: Vec<Option<Leaf>>,
}

#[derive(Clone, Copy)]
pub struct Uberblock {
    pub txg: u64,
    pub timestamp: u64,
    pub rootbp: Bp,
}

#[derive(Default)]
pub struct IoStats {
    pub reads: AtomicU64,
    pub bytes: AtomicU64,
    pub stale: AtomicU64,
    pub reconstructed: AtomicU64,
    pub unverified: AtomicU64,
}

pub struct Pool {
    pub name: String,
    pub guid: u64,
    pub tops: Vec<Option<Top>>,
    pub ub: Uberblock,
    pub stats: IoStats,
    /// Leaves whose labels we read uberblocks from.
    ub_slot_shift: u32,
}

struct Label {
    cfg: NvList,
    ubs: Vec<u8>,
    /// Device offset of the uberblock ring (the label checksum is seeded with it).
    ring_off: u64,
}

fn read_label(leaf: &Leaf) -> Option<Label> {
    for l in 0..2u64 {
        let Ok(b) = leaf.read(l * LABEL_SIZE, LABEL_SIZE as usize) else { continue };
        let Ok(cfg) = nvlist::parse(&b[16 << 10..128 << 10]) else { continue };
        if cfg.u64("pool_guid").is_some() && cfg.list("vdev_tree").is_some() {
            return Some(Label { cfg, ubs: b[128 << 10..].to_vec(), ring_off: l * LABEL_SIZE + (128 << 10) });
        }
    }
    None
}

/// The newest valid uberblock in one label's ring. `ring_off` is the ring's device offset.
fn best_uberblock(ring: &[u8], shift: u32, ring_off: u64) -> Option<Uberblock> {
    let size = 1usize << shift;
    let mut best: Option<Uberblock> = None;
    for (i, slot) in ring.chunks_exact(size).enumerate() {
        if le64(slot, 0) != UB_MAGIC {
            continue;
        }
        let txg = le64(slot, 16);
        if best.as_ref().is_some_and(|b| b.txg >= txg) {
            continue;
        }
        // Label checksum: SHA-256 of the slot with the checksum field holding the offset.
        let eck = size - 40;
        if le64(slot, eck) != ECK_MAGIC {
            continue;
        }
        let stored = [le64(slot, eck + 8), le64(slot, eck + 16), le64(slot, eck + 24), le64(slot, eck + 32)];
        let mut tmp = slot.to_vec();
        tmp[eck + 8..].fill(0);
        tmp[eck + 8..eck + 16].copy_from_slice(&(ring_off + (i * size) as u64).to_le_bytes());
        if cksum::sha256(&tmp) != stored {
            continue;
        }
        best = Some(Uberblock { txg, timestamp: le64(slot, 32), rootbp: Bp::from(&slot[40..168]) });
    }
    best
}

/// The GUID of the pool the kernel has imported under `name`, if any.
pub fn imported_guid(name: &str) -> Option<u64> {
    if name.contains('/') || name.starts_with('.') {
        return None;
    }
    std::fs::read_to_string(format!("/proc/spl/kstat/zfs/{name}/guid")).ok()?.trim().parse().ok()
}

impl Pool {
    /// Finds the named pool among the system's block devices.
    pub fn open(name: &str) -> Result<Pool> {
        let mut paths = Vec::new();
        for e in std::fs::read_dir("/sys/class/block")?.flatten() {
            let n = e.file_name();
            let s = n.to_string_lossy();
            if s.starts_with("loop") || s.starts_with("ram") || s.starts_with("zd") {
                continue;
            }
            paths.push(Path::new("/dev").join(&*s));
        }
        Pool::open_devices(name, &paths)
    }

    /// Assembles the named pool from the given devices or files (others are ignored).
    pub fn open_devices(name: &str, paths: &[PathBuf]) -> Result<Pool> {
        let mut found: Vec<(Leaf, Label)> = Vec::new();
        for p in paths {
            let Ok(leaf) = Leaf::open(p) else { continue };
            let Some(label) = read_label(&leaf) else { continue };
            // 2 = destroyed
            if label.cfg.str("name") == Some(name) && label.cfg.u64("state") != Some(2) {
                found.push((leaf, label));
            }
        }
        // Several pools can share a name: old labels on reused disks, or another disk
        // (a USB stick, say) carrying a pool of the same name. When the pool is imported,
        // the kernel says which one it is: take exactly that one. Otherwise fall back to
        // the labels with the newest txg.
        let guid = match imported_guid(name) {
            Some(g) => {
                if !found.iter().any(|(_, l)| l.cfg.u64("pool_guid") == Some(g)) {
                    return Err(Error::Format(format!("pool '{name}' is imported, but none of its devices were found")));
                }
                g
            }
            None => found
                .iter()
                .max_by_key(|(_, l)| l.cfg.u64("txg").unwrap_or(0))
                .and_then(|(_, l)| l.cfg.u64("pool_guid"))
                .ok_or_else(|| Error::Format(format!("no devices found for pool '{name}'")))?,
        };
        found.retain(|(_, l)| l.cfg.u64("pool_guid") == Some(guid));
        let ntops = found.iter().filter_map(|(_, l)| l.cfg.u64("vdev_children")).max().unwrap_or(0) as usize;
        let mut tops: Vec<Option<Top>> = (0..ntops).map(|_| None).collect();
        let mut ub: Option<Uberblock> = None;
        let mut ub_slot_shift = 10;
        for (leaf, label) in found {
            let tree = label.cfg.list("vdev_tree").unwrap();
            let (Some(id), Some(ty)) = (tree.u64("id"), tree.str("type")) else { continue };
            let ashift = tree.u64("ashift").unwrap_or(9) as u32;
            let shift = ashift.clamp(10, 13);
            if let Some(u) = best_uberblock(&label.ubs, shift, label.ring_off) {
                if ub.as_ref().is_none_or(|b| b.txg < u.txg) {
                    ub = Some(u);
                    ub_slot_shift = shift;
                }
            }
            let my_guid = label.cfg.u64("guid");
            let kids = tree.lists("children");
            let (kind, n, idx) = match ty {
                "disk" | "file" => (Kind::Disk, 1, Some(0)),
                "mirror" => (Kind::Mirror, kids.len(), kids.iter().position(|k| k.u64("guid") == my_guid)),
                "raidz" => {
                    if tree.u64("raidz_expand_txg").is_some() || tree.get("raidz_expanding").is_some() {
                        return Err(Error::Unsupported("expanded raidz vdev".into()));
                    }
                    (
                        Kind::Raidz { nparity: tree.u64("nparity").unwrap_or(1) as usize },
                        kids.len(),
                        kids.iter().position(|k| k.u64("guid") == my_guid),
                    )
                }
                // Spares and replacing vdevs nest one level deeper; log devices hold no
                // dataset blocks. Leave them out: reads that need them fail cleanly.
                _ => continue,
            };
            let Some(idx) = idx else { continue };
            if id as usize >= tops.len() {
                continue;
            }
            let top = tops[id as usize].get_or_insert_with(|| Top { kind, ashift, children: (0..n).map(|_| None).collect() });
            if idx < top.children.len() {
                top.children[idx] = Some(leaf);
            }
        }
        let Some(ub) = ub else { return fmt_err(format!("pool '{name}': no valid uberblock")) };
        if !ub.rootbp.little_endian() {
            return Err(Error::Unsupported("big-endian pool".into()));
        }
        Ok(Pool { name: name.into(), guid, tops, ub, stats: IoStats::default(), ub_slot_shift })
    }

    /// Re-reads the uberblock rings and moves to the newest committed txg.
    pub fn refresh(&mut self) -> Result<u64> {
        let mut best = self.ub;
        for leaf in self.tops.iter().flatten().flat_map(|t| t.children.iter().flatten()) {
            let Ok(ring) = leaf.read(128 << 10, 128 << 10) else { continue };
            if let Some(u) = best_uberblock(&ring, self.ub_slot_shift, 128 << 10) {
                if u.txg > best.txg {
                    best = u;
                }
            }
        }
        self.ub = best;
        Ok(best.txg)
    }

    pub fn device_paths(&self) -> Vec<PathBuf> {
        self.tops.iter().flatten().flat_map(|t| t.children.iter().flatten()).map(|l| l.path.clone()).collect()
    }

    fn read_leaf(&self, leaf: &Leaf, off: u64, len: usize) -> Result<Vec<u8>> {
        self.stats.reads.fetch_add(1, Ordering::Relaxed);
        self.stats.bytes.fetch_add(len as u64, Ordering::Relaxed);
        Ok(leaf.read(off + DATA_START, len)?)
    }

    fn read_raidz(&self, top: &Top, nparity: usize, off: u64, psize: usize) -> Result<Vec<u8>> {
        let ash = top.ashift;
        let dcols = top.children.len() as u64;
        let np = nparity as u64;
        let b = off >> ash;
        let s = (psize as u64).div_ceil(1 << ash);
        let f = b % dcols;
        let o = (b / dcols) << ash;
        let q = s / (dcols - np);
        let r = s - q * (dcols - np);
        let bc = if r == 0 { 0 } else { r + np };
        let acols = if q == 0 { bc } else { dcols };
        // (device index, device offset, size) per column; parity columns first.
        let mut cols: Vec<(usize, u64, usize)> = (0..acols)
            .map(|c| {
                let (mut col, mut coff) = (f + c, o);
                if col >= dcols {
                    col -= dcols;
                    coff += 1 << ash;
                }
                (col as usize, coff, ((if c < bc { q + 1 } else { q }) << ash) as usize)
            })
            .collect();
        // RAID-Z1 swaps the parity and first data column on odd megabytes.
        if nparity == 1 && off & (1 << 20) != 0 && cols.len() > 1 {
            let (d0, o0) = (cols[0].0, cols[0].1);
            (cols[0].0, cols[0].1) = (cols[1].0, cols[1].1);
            (cols[1].0, cols[1].1) = (d0, o0);
        }
        let read = |c: &(usize, u64, usize)| -> Option<Vec<u8>> {
            let leaf = top.children[c.0].as_ref()?;
            self.read_leaf(leaf, c.1, c.2).ok()
        };
        let mut data: Vec<Option<Vec<u8>>> = cols[nparity..].iter().map(read).collect();
        let missing: Vec<usize> = (0..data.len()).filter(|&i| data[i].is_none()).collect();
        if missing.len() > 1 {
            return Err(Error::Unsupported("raidz block with more than one missing data column".into()));
        }
        if let Some(&m) = missing.first() {
            // P is the XOR of every data column (short columns count as zero-padded).
            let mut p = read(&cols[0]).ok_or_else(|| Error::Unsupported("raidz: data and P parity both missing".into()))?;
            for d in data.iter().flatten() {
                for (x, y) in p.iter_mut().zip(d) {
                    *x ^= y;
                }
            }
            p.truncate(cols[nparity + m].2);
            data[m] = Some(p);
            self.stats.reconstructed.fetch_add(1, Ordering::Relaxed);
        }
        let mut out = Vec::with_capacity(psize + (1 << ash));
        for d in data.into_iter().flatten() {
            out.extend_from_slice(&d);
        }
        out.truncate(psize);
        Ok(out)
    }

    fn read_dva(&self, d: Dva, psize: usize) -> Result<Vec<u8>> {
        if d.gang {
            return Err(Error::Unsupported("gang block".into()));
        }
        let top = self
            .tops
            .get(d.vdev as usize)
            .and_then(|t| t.as_ref())
            .ok_or_else(|| Error::Unsupported(format!("vdev {} not available", d.vdev)))?;
        match top.kind {
            Kind::Disk | Kind::Mirror => {
                let mut last = Error::Unsupported("no readable child device".into());
                for leaf in top.children.iter().flatten() {
                    match self.read_leaf(leaf, d.offset, psize) {
                        Ok(v) => return Ok(v),
                        Err(e) => last = e,
                    }
                }
                Err(last)
            }
            Kind::Raidz { nparity } => self.read_raidz(top, nparity, d.offset, psize),
        }
    }

    /// Reads, verifies and decompresses the block a pointer refers to.
    pub fn read_bp(&self, bp: &Bp) -> Result<Vec<u8>> {
        let lsize = bp.lsize();
        if bp.embedded() {
            return compress::decompress(bp.compression(), &bp.embedded_payload(), lsize);
        }
        if bp.is_hole() {
            return Ok(vec![0; lsize]);
        }
        if bp.encrypted() {
            return Err(Error::Unsupported("encrypted block".into()));
        }
        let psize = bp.psize();
        let mut last = Error::Stale;
        for i in 0..3 {
            let Some(d) = bp.dva(i) else { continue };
            let raw = match self.read_dva(d, psize) {
                Ok(r) => r,
                Err(e) => {
                    last = e;
                    continue;
                }
            };
            let ok = match bp.checksum() {
                7 => cksum::fletcher4(&raw) == bp.cksum(),
                8 => cksum::sha256(&raw) == bp.cksum(),
                _ => {
                    self.stats.unverified.fetch_add(1, Ordering::Relaxed);
                    true
                }
            };
            if !ok {
                self.stats.stale.fetch_add(1, Ordering::Relaxed);
                last = Error::Stale;
                continue;
            }
            return compress::decompress(bp.compression(), &raw, lsize);
        }
        Err(last)
    }
}
