//! ZFS backend for the index: builds it from the pool's devices and keeps it current
//! with a transaction-group cursor.
//!
//! Every ZFS block pointer records the txg it was born in. To catch up from txg `T`, we
//! walk the dataset's dnode array from the newest uberblock and skip every subtree born
//! at or before `T`. What remains are the dnode blocks rewritten since; a directory in
//! one of them whose own block pointers are newer than `T` had entries added, removed or
//! renamed, and is re-read. That is exact (no timestamp margins) and costs I/O
//! proportional to the change, the way the jbd2 cursor does on ext4.

use crate::index::{assemble, new_gen, now_secs, Base, Delta, DirPatch, Fallback, Kid, Kids, Meta, OvDir, Report, Snapshot, State, ROOT_INO};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use crate::out::ft;
use ext4::par::DirRead;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zfs::dsl::Dataset;
use zfs::pool::Pool;
use zfs::scan::{self, DirList};

pub struct ZfsSrc {
    pub pool: Pool,
    pub ds: Dataset,
}

/// Why a catch-up could not finish.
pub enum Stop {
    /// Blocks changed underneath us: retry from a newer uberblock.
    Stale,
    /// The index can't be brought forward: rebuild it.
    Rebuild(String),
}

fn dt_to_ft(dt: u8) -> u8 {
    match dt {
        8 => ft::REG,
        4 => ft::DIR,
        10 => ft::LNK,
        2 => ft::CHR,
        6 => ft::BLK,
        1 => ft::FIFO,
        12 => ft::SOCK,
        _ => ft::UNKNOWN,
    }
}

impl ZfsSrc {
    /// Opens the pool behind `dataset`. The devices found are remembered in
    /// `<cache_dir>/zfs-<pool>.devs`, so later runs read only those labels.
    pub fn open(dataset: &str, cache_dir: &Path, rescan: bool) -> Result<ZfsSrc, String> {
        let pool_name = dataset.split('/').next().unwrap_or(dataset);
        // Tests use file-backed pools, which a block-device scan can't find.
        if let Some(list) = std::env::var_os("FFIND_ZFS_DEVS") {
            let paths: Vec<PathBuf> = std::env::split_paths(&list).collect();
            let pool = Pool::open_devices(pool_name, &paths).map_err(|e| format!("cannot read pool {pool_name}: {e}"))?;
            let ds = Dataset::open(&pool, dataset).map_err(|e| format!("cannot open dataset {dataset}: {e}"))?;
            return Ok(ZfsSrc { pool, ds });
        }
        let memo = cache_dir.join(format!("zfs-{pool_name}.devs"));
        if !rescan {
            if let Ok(text) = std::fs::read_to_string(&memo) {
                let paths: Vec<PathBuf> = text.lines().map(PathBuf::from).collect();
                if let Ok(pool) = Pool::open_devices(pool_name, &paths) {
                    if let Ok(ds) = Dataset::open(&pool, dataset) {
                        return Ok(ZfsSrc { pool, ds });
                    }
                }
            }
        }
        let pool = Pool::open(pool_name).map_err(|e| format!("cannot read pool {pool_name}: {e}"))?;
        let ds = Dataset::open(&pool, dataset).map_err(|e| format!("cannot open dataset {dataset}: {e}"))?;
        let list: Vec<String> = pool.device_paths().iter().map(|p| p.to_string_lossy().into_owned()).collect();
        let _ = std::fs::write(&memo, list.join("\n"));
        Ok(ZfsSrc { pool, ds })
    }

    /// Moves to the newest committed txg. Returns false if there is none newer.
    pub fn refresh(&mut self) -> Result<bool, String> {
        let old = self.pool.ub.txg;
        self.pool.refresh().map_err(|e| e.to_string())?;
        if self.pool.ub.txg == old {
            return Ok(false);
        }
        let name = self.ds.name.clone();
        self.ds = Dataset::open(&self.pool, &name).map_err(|e| e.to_string())?;
        Ok(true)
    }

    pub fn uuid(&self) -> [u8; 16] {
        let mut u = [0u8; 16];
        u[..8].copy_from_slice(&self.pool.guid.to_le_bytes());
        u[8..].copy_from_slice(&self.ds.guid.to_le_bytes());
        u
    }

    pub fn db_name(&self) -> String {
        format!("zfs-{:016x}-{:016x}", self.pool.guid, self.ds.guid)
    }

    /// The index keys directories by a 32-bit number and expects the root at 2; ZFS
    /// object numbers are 48-bit with the root elsewhere. Swap the two, reject the rest.
    pub fn ino(&self, obj: u64) -> Option<u32> {
        let o = if obj == self.ds.root {
            ROOT_INO as u64
        } else if obj == ROOT_INO as u64 {
            self.ds.root
        } else {
            obj
        };
        u32::try_from(o).ok()
    }

    fn state(&self, started: i64) -> State {
        State {
            jvalid: true,
            txg: self.pool.ub.txg,
            blocks_count: self.ds.birth,
            // The head's deadlist object, to notice a rollback (see `catch_up_zfs`).
            kbytes_written: self.ds.deadlist_obj,
            updated_at: started,
            ..Default::default()
        }
    }

    fn convert(&self, l: DirList) -> Result<(DirRead, Vec<usize>, Vec<usize>), String> {
        let mut ino = Vec::with_capacity(l.obj.len());
        for &o in &l.obj {
            ino.push(self.ino(o).ok_or_else(|| format!("object number {o} does not fit the index"))?);
        }
        let dr = DirRead {
            start: l.start,
            ino,
            ftype: l.dtype.iter().map(|&t| dt_to_ft(t)).collect(),
            nlen: l.nlen,
            noff: l.noff,
            names: l.names,
            // The tag is the ZAP block the entry lives in.
            tag: l.blk,
            ..Default::default()
        };
        Ok((dr, l.stale, l.unsupported.into_iter().map(|u| u.0).collect()))
    }
}

fn kids_of(dr: &DirRead, i: usize) -> Vec<Kid> {
    (dr.start[i] as usize..dr.start[i + 1] as usize)
        .map(|e| Kid { ino: dr.ino[e], ftype: dr.ftype[e], tag: dr.tag[e], name: dr.name(e).into() })
        .collect()
}

impl Snapshot {
    /// Full scan of the dataset as of the pool's current uberblock.
    pub fn build_zfs(src: &mut ZfsSrc, threads: usize, fallback: Fallback) -> Result<(Snapshot, Report), String> {
        let t = Instant::now();
        let st = src.state(now_secs());
        let ch = scan::changed_dirs(&src.pool, &src.ds.os, 0, threads).map_err(|e| e.to_string())?;
        let list = scan::read_dirs(&src.pool, &ch.dirs, threads);
        let (dr, stale, unsupported) = src.convert(list)?;
        let skip: HashSet<usize> = stale.iter().chain(&unsupported).copied().collect();
        let mut metas = Vec::with_capacity(ch.dirs.len());
        for d in &ch.dirs {
            let ino = src.ino(d.obj).ok_or_else(|| format!("object number {} does not fit the index", d.obj))?;
            metas.push(Meta { ino, gen: 0, mtime: d.dn.data_birth() as i64, ctime: 0 });
        }
        let items: Vec<(Meta, Kids)> =
            metas.iter().enumerate().map(|(i, m)| (*m, if skip.contains(&i) { Kids::Empty } else { Kids::Read(&dr, i) })).collect();
        let uuid = src.uuid();
        let mut snap = Snapshot::new(Base::owned(assemble(items), uuid, new_gen(), st));
        let mut rep = Report { mode: "full build".into(), dirs_reread: ch.dirs.len(), ..Default::default() };
        let mut dirty = false;
        // Directories this reader can't decode (gang blocks, zstd): list them via the mount.
        let mut fix = Delta { st, ..Default::default() };
        for &i in &unsupported {
            if let Some(kids) = snap.internal_path(metas[i].ino).and_then(|p| fallback(&p)) {
                fix.dirs.push(OvDir { meta: metas[i], kids });
            }
        }
        rep.fallback_dirs = fix.dirs.len();
        if !fix.is_empty() {
            snap.apply(fix);
            dirty = true;
        }
        // Anything that failed its checksum changed after our uberblock: a catch-up from
        // that txg re-reads exactly those. Wait for the next txg if it isn't out yet.
        if ch.stale_blocks > 0 || !stale.is_empty() {
            let mut done = false;
            for _ in 0..50 {
                if !src.refresh()? {
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }
                match snap.catch_up_zfs(src, threads, fallback) {
                    Ok((_, Some(d))) => {
                        snap.apply(d);
                        dirty = true;
                        done = true;
                        break;
                    }
                    Ok((_, None)) => {
                        done = true;
                        break;
                    }
                    Err(Stop::Stale) => continue,
                    Err(Stop::Rebuild(e)) => return Err(e),
                }
            }
            if !done {
                return Err("the pool kept changing under the scan".into());
            }
        }
        if dirty {
            let st = snap.st;
            snap = Snapshot::new(Base::owned(snap.compact(), uuid, new_gen(), st));
        }
        rep.elapsed = t.elapsed();
        Ok((snap, rep))
    }

    /// Brings the index from its saved txg to the pool's current uberblock.
    pub fn catch_up_zfs(&self, src: &ZfsSrc, threads: usize, fallback: Fallback) -> Result<(Report, Option<Delta>), Stop> {
        let t = Instant::now();
        let (from, to) = (self.st.txg, src.pool.ub.txg);
        let mut rep = Report { mode: "txg cursor".into(), ..Default::default() };
        if !self.st.jvalid || to < from {
            return Err(Stop::Rebuild("the pool is at an older txg than the index".into()));
        }
        // `zfs rollback` and `zfs receive -F` put an older tree in place: blocks we indexed
        // are gone, yet nothing that remains is newer than the cursor. They swap in a new
        // deadlist object. So does taking a snapshot, but that snapshot is newer than the
        // cursor, while a rollback target is not.
        let rolled_back = src.ds.deadlist_obj != self.st.kbytes_written && src.ds.prev_snap_txg <= from;
        if rolled_back || src.ds.birth < self.st.blocks_count {
            return Err(Stop::Rebuild("the dataset was rolled back".into()));
        }
        if to == from {
            rep.mode = "txg cursor: no new transaction groups".into();
            rep.elapsed = t.elapsed();
            return Ok((rep, None));
        }
        let st = src.state(now_secs());
        rep.txns = (to - from).min(u32::MAX as u64) as u32;
        if src.ds.birth <= from {
            // The pool moved on, this dataset didn't.
            rep.mode = "txg cursor: dataset unchanged".into();
            rep.elapsed = t.elapsed();
            return Ok((rep, Some(Delta { st, ..Default::default() })));
        }
        let hard = |e: zfs::Error| match e {
            zfs::Error::Stale => Stop::Stale,
            e => Stop::Rebuild(e.to_string()),
        };
        let mut ch = scan::changed_dirs(&src.pool, &src.ds.os, from, threads).map_err(hard)?;
        if ch.stale_blocks > 0 {
            return Err(Stop::Stale);
        }
        rep.logged_blocks = ch.dnode_blocks;
        let mut delta = Delta { st, ..Default::default() };
        let changed: HashSet<u64> = ch.dirs.iter().map(|d| d.obj).collect();

        // Entry-level path. A directory's name table (its ZAP object) is a tree of
        // blocks, each stamped with the txg that wrote it. For a directory the index
        // already has, read only the blocks written since the cursor and replace the
        // entries that lived in them. Anything else is read whole below.
        let mut whole: Vec<scan::DirObj> = Vec::new();
        let mut cand: Vec<(scan::DirObj, u32)> = Vec::new();
        for d in std::mem::take(&mut ch.dirs) {
            match src.ino(d.obj).filter(|&i| self.dir(i).is_some_and(|k| self.tags_known(k))) {
                Some(i) => cand.push((d, i)),
                None => whole.push(d),
            }
        }
        enum Piece {
            Patch(DirPatch, usize),
            Whole,
            Stale,
        }
        let next = AtomicUsize::new(0);
        let pieces: Mutex<Vec<(usize, Piece)>> = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..threads.clamp(1, cand.len().max(1)) {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((d, ino)) = cand.get(i) else { break };
                    let mut now: Vec<Kid> = Vec::new();
                    let mut fits = true;
                    let r = zfs::zap::changed_entries(&src.pool, &d.dn, from, |name, v, blk| {
                        if name.len() > 255 {
                            return;
                        }
                        match (src.ino(v & ((1 << 48) - 1)), u32::try_from(blk)) {
                            (Some(kid), Ok(tag)) => now.push(Kid { ino: kid, ftype: dt_to_ft((v >> 60) as u8), tag, name: name.into() }),
                            _ => fits = false,
                        }
                    });
                    let piece = match r {
                        Ok(c) if fits => {
                            let blocks: HashSet<u64> = c.blocks.iter().copied().collect();
                            let gone = |tag: u32| blocks.contains(&(tag as u64)) || c.freed.iter().any(|&(lo, hi)| (tag as u64) >= lo && (tag as u64) < hi);
                            let meta = Meta { ino: *ino, gen: 0, mtime: d.dn.data_birth() as i64, ctime: 0 };
                            match self.patch_pieces(meta, gone, now) {
                                Some(p) => Piece::Patch(p, c.blocks.len()),
                                None => Piece::Whole,
                            }
                        }
                        Err(zfs::Error::Stale) => Piece::Stale,
                        // Something this reader can't decode: the whole-directory path
                        // knows how to fall back to the mount.
                        _ => Piece::Whole,
                    };
                    pieces.lock().unwrap().push((i, piece));
                });
            }
        });
        let mut pieces = pieces.into_inner().unwrap();
        pieces.sort_unstable_by_key(|p| std::cmp::Reverse(p.0));
        for (i, piece) in pieces {
            match piece {
                Piece::Stale => return Err(Stop::Stale),
                Piece::Whole => whole.push(cand.swap_remove(i).0),
                Piece::Patch(p, n) => {
                    rep.dirs_patched += 1;
                    rep.pieces_read += n;
                    delta.patches.push(p);
                }
            }
        }
        whole.sort_unstable_by_key(|d| d.obj);

        let list = scan::read_dirs(&src.pool, &whole, threads);
        let (dr, stale, unsupported) = src.convert(list).map_err(Stop::Rebuild)?;
        if !stale.is_empty() {
            return Err(Stop::Stale);
        }
        let unsupported: HashSet<usize> = unsupported.into_iter().collect();
        // Known directories whose object is something else now, or was freed.
        for &obj in &ch.not_dirs {
            if let Some(ino) = src.ino(obj) {
                if obj != src.ds.root && self.dir(ino).is_some() {
                    delta.removed.push(ino);
                }
            }
        }
        for &(lo, hi) in &ch.freed {
            for ino in self.dirs_in_range(lo, hi) {
                // (Numbers 2 and the root's are swapped in the index: check the real one.)
                let obj = if ino == ROOT_INO { src.ds.root } else { ino as u64 };
                if obj >= lo && obj < hi && obj != src.ds.root && !changed.contains(&obj) {
                    delta.removed.push(ino);
                }
            }
        }
        delta.removed.sort_unstable();
        delta.removed.dedup();
        for (i, d) in whole.iter().enumerate() {
            let ino = src.ino(d.obj).ok_or_else(|| Stop::Rebuild(format!("object number {} does not fit the index", d.obj)))?;
            let meta = Meta { ino, gen: 0, mtime: d.dn.data_birth() as i64, ctime: 0 };
            let kids = if unsupported.contains(&i) {
                rep.fallback_dirs += 1;
                // Only reachable by path if the index already knows it; a brand-new
                // directory we can't decode stays empty until it changes again.
                self.internal_path(ino).and_then(|p| fallback(&p)).unwrap_or_default()
            } else {
                kids_of(&dr, i)
            };
            delta.dirs.push(OvDir { meta, kids });
        }
        rep.dirs_reread = delta.dirs.len();
        rep.dirs_removed = delta.removed.len();
        rep.elapsed = t.elapsed();
        Ok((rep, Some(delta)))
    }
}
