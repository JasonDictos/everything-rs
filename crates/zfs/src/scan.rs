//! Finding directories (all of them, or only those changed since a txg) and reading
//! their entries, in parallel.

use crate::bp::Bp;
use crate::dnode::{ot, Dnode, Objset, SLOT};
use crate::pool::Pool;
use crate::{zap, Error, Result};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

pub struct DirObj {
    pub obj: u64,
    pub dn: Dnode,
}

#[derive(Default)]
pub struct Changes {
    /// Directories whose entries changed after `min_txg` (all directories for 0).
    pub dirs: Vec<DirObj>,
    /// Objects in rewritten dnode blocks that are not directories now (only collected
    /// for `min_txg > 0`): a directory the caller knows by that number is gone.
    pub not_dirs: Vec<u64>,
    /// Object ranges `[lo, hi)` freed wholesale after `min_txg`.
    pub freed: Vec<(u64, u64)>,
    /// Dnode blocks that failed their checksum: changed again after our uberblock.
    pub stale_blocks: usize,
    pub dnode_blocks: usize,
}

/// Runs `f` over `items` on `threads` threads, collecting per-thread output.
fn par_each<T: Sync, R: Send>(items: &[T], threads: usize, chunk: usize, f: impl Fn(usize, &[T], &mut R) + Sync, new: impl Fn() -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let nchunks = items.len().div_ceil(chunk);
    let out: Mutex<Vec<R>> = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..threads.clamp(1, nchunks.max(1)) {
            s.spawn(|| {
                let mut r = new();
                loop {
                    let c = next.fetch_add(1, Ordering::Relaxed);
                    if c >= nchunks {
                        break;
                    }
                    f(c, &items[c * chunk..((c + 1) * chunk).min(items.len())], &mut r);
                }
                out.lock().unwrap().push(r);
            });
        }
    });
    out.into_inner().unwrap()
}

/// Walks the object set's dnode array, descending only into blocks born after `min_txg`.
pub fn changed_dirs(pool: &Pool, os: &Objset, min_txg: u64, threads: usize) -> Result<Changes> {
    let bs = os.meta.block_size();
    let per = (bs / SLOT) as u64;
    let (blocks, holes) = os.meta.changed_blocks(pool, min_txg)?;
    let mut ch = Changes { dnode_blocks: blocks.len(), ..Default::default() };
    ch.freed = holes.into_iter().map(|(a, b)| (a * per, b * per)).collect();
    let hard: Mutex<Option<Error>> = Mutex::new(None);
    let parts = par_each(
        &blocks,
        threads,
        16,
        |_, items: &[(u64, Bp)], r: &mut Changes| {
            for (blkid, bp) in items {
                let data = match pool.read_bp(bp) {
                    Ok(d) => d,
                    Err(Error::Stale) => {
                        r.stale_blocks += 1;
                        continue;
                    }
                    Err(e) => {
                        *hard.lock().unwrap() = Some(e);
                        continue;
                    }
                };
                let mut s = 0usize;
                let n = data.len() / SLOT;
                while s < n {
                    let raw = &data[s * SLOT..];
                    let ty = raw[0];
                    let obj = blkid * per + s as u64;
                    let slots = if ty == ot::NONE { 1 } else { raw[12] as usize + 1 };
                    if ty == ot::DIRECTORY {
                        let end = (slots * SLOT).min(raw.len());
                        if let Ok(dn) = Dnode::from(&raw[..end]) {
                            if dn.data_birth() > min_txg || min_txg == 0 {
                                r.dirs.push(DirObj { obj, dn });
                            }
                        }
                    } else if min_txg > 0 {
                        r.not_dirs.push(obj);
                    }
                    s += slots;
                }
            }
        },
        Changes::default,
    );
    if let Some(e) = hard.into_inner().unwrap() {
        return Err(e);
    }
    for p in parts {
        ch.dirs.extend(p.dirs);
        ch.not_dirs.extend(p.not_dirs);
        ch.stale_blocks += p.stale_blocks;
    }
    ch.dirs.sort_unstable_by_key(|d| d.obj);
    Ok(ch)
}

/// Entries of many directories, grouped in input order.
#[derive(Default)]
pub struct DirList {
    /// `start[i]..start[i + 1]` are the entries of input directory `i`.
    pub start: Vec<u32>,
    pub obj: Vec<u64>,
    /// `DT_*` type from the directory entry (4 = directory, 8 = regular file, ...).
    pub dtype: Vec<u8>,
    pub nlen: Vec<u8>,
    pub noff: Vec<u32>,
    pub names: Vec<u8>,
    /// The ZAP block each entry was read from.
    pub blk: Vec<u32>,
    /// Input indices that failed their checksums (changed since our uberblock).
    pub stale: Vec<usize>,
    /// Input indices this reader can't decode (the caller should list them another way).
    pub unsupported: Vec<(usize, String)>,
}

impl DirList {
    pub fn name(&self, e: usize) -> &[u8] {
        let o = self.noff[e] as usize;
        &self.names[o..o + self.nlen[e] as usize]
    }
}

#[derive(Default)]
struct Part {
    chunks: Vec<(usize, DirList, Vec<u32>)>,
}

pub fn read_dirs(pool: &Pool, dirs: &[DirObj], threads: usize) -> DirList {
    const CHUNK: usize = 32;
    let parts = par_each(
        dirs,
        threads,
        CHUNK,
        |c, items: &[DirObj], r: &mut Part| {
            let mut l = DirList::default();
            let mut counts = Vec::with_capacity(items.len());
            for (k, d) in items.iter().enumerate() {
                let (e0, n0) = (l.obj.len(), l.names.len());
                let res = zap::entries(pool, &d.dn, |name, v, blk| {
                    if name.len() > 255 {
                        return;
                    }
                    l.blk.push(blk as u32);
                    l.obj.push(v & ((1 << 48) - 1));
                    l.dtype.push((v >> 60) as u8);
                    l.nlen.push(name.len() as u8);
                    l.noff.push(l.names.len() as u32);
                    l.names.extend_from_slice(name);
                });
                if let Err(e) = res {
                    l.obj.truncate(e0);
                    l.blk.truncate(e0);
                    l.dtype.truncate(e0);
                    l.nlen.truncate(e0);
                    l.noff.truncate(e0);
                    l.names.truncate(n0);
                    match e {
                        Error::Stale => l.stale.push(c * CHUNK + k),
                        e => l.unsupported.push((c * CHUNK + k, e.to_string())),
                    }
                }
                counts.push((l.obj.len() - e0) as u32);
            }
            r.chunks.push((c, l, counts));
        },
        Part::default,
    );
    let mut chunks: Vec<(usize, DirList, Vec<u32>)> = parts.into_iter().flat_map(|p| p.chunks).collect();
    chunks.sort_unstable_by_key(|c| c.0);
    let total: usize = chunks.iter().map(|c| c.1.obj.len()).sum();
    let bytes: usize = chunks.iter().map(|c| c.1.names.len()).sum();
    let mut out = DirList::default();
    out.start.reserve_exact(dirs.len() + 1);
    out.obj.reserve_exact(total);
    out.blk.reserve_exact(total);
    out.dtype.reserve_exact(total);
    out.nlen.reserve_exact(total);
    out.noff.reserve_exact(total);
    out.names.reserve_exact(bytes);
    out.start.push(0);
    for (_, l, counts) in chunks {
        let base = out.names.len() as u32;
        let mut at = out.obj.len() as u32;
        for n in counts {
            at += n;
            out.start.push(at);
        }
        out.obj.extend(l.obj);
        out.blk.extend(l.blk);
        out.dtype.extend(l.dtype);
        out.nlen.extend(l.nlen);
        out.noff.extend(l.noff.iter().map(|o| o + base));
        out.names.extend(l.names);
        out.stale.extend(l.stale);
        out.unsupported.extend(l.unsupported);
    }
    out
}
