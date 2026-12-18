//! btrfs backend for the index: reads a mounted subvolume through the kernel's
//! tree-search ioctl and follows it with a transaction-id cursor.
//!
//! This reads the kernel's b-tree rather than the disk, so every RAID profile and device
//! layout works. It still lags a little: btrfs batches directory updates in memory
//! ("delayed items") and only inserts them into the tree at the next commit, which can
//! be minutes away (`commit=`). So, as on ext4, a search first nudges a commit (`syncfs`).
//!
//! Nested subvolumes and snapshots have their own inode numbers. They are recorded as
//! directory entries with inode [`NESTED`], and searched by walking.

use crate::index::{assemble, new_gen, now_secs, Base, Delta, Kid, Kids, Meta, OvDir, Report, Snapshot, State, D, ROOT_INO};
use crate::out::ft;
use btrfs::{Buf, Subvolume, ROOT_DIR};
use ext4::par::DirRead;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// Index inode number given to entries that are other subvolumes (never a real inode).
pub const NESTED: u32 = 1;

pub struct BtrfsSrc {
    pub sv: Subvolume,
}

/// Index number for a btrfs inode: the subvolume's root directory (256) becomes the
/// index root; numbers below 256 don't occur in a subvolume tree.
pub fn index_ino(ino: u64) -> Option<u32> {
    if ino == ROOT_DIR {
        return Some(ROOT_INO);
    }
    u32::try_from(ino).ok().filter(|&i| i > ROOT_DIR as u32)
}

fn btrfs_ino(ino: u32) -> u64 {
    if ino == ROOT_INO {
        ROOT_DIR
    } else {
        ino as u64
    }
}

impl BtrfsSrc {
    pub fn open(point: &std::path::Path) -> Result<BtrfsSrc, String> {
        let sv = Subvolume::open(point).map_err(|e| format!("cannot read btrfs subvolume at {}: {e}", point.display()))?;
        Ok(BtrfsSrc { sv })
    }

    pub fn uuid(&self) -> [u8; 16] {
        let mut u = self.sv.fsid;
        for (a, b) in u[8..].iter_mut().zip(self.sv.id.to_le_bytes()) {
            *a ^= b;
        }
        u
    }

    pub fn db_name(&self) -> String {
        let hex: String = self.sv.fsid.iter().map(|b| format!("{b:02x}")).collect();
        format!("btrfs-{hex}-{}", self.sv.id)
    }

    fn state(&self, generation: u64, started: i64) -> State {
        State { jvalid: true, txg: generation, updated_at: started, ..Default::default() }
    }

    /// Reads many directories in parallel. Returns their entries (in input order), the
    /// subdirectories they list, and the first error.
    fn read_many(&self, dirs: &[u32], threads: usize) -> Result<(DirRead, Vec<u32>), String> {
        const CHUNK: usize = 64;
        type Part = Vec<(usize, Vec<Vec<(u32, u8, Vec<u8>)>>)>;
        let next = AtomicUsize::new(0);
        let nchunks = dirs.len().div_ceil(CHUNK);
        let parts: Mutex<Part> = Mutex::new(Vec::new());
        let err: Mutex<Option<String>> = Mutex::new(None);
        std::thread::scope(|s| {
            for _ in 0..threads.clamp(1, nchunks.max(1)) {
                s.spawn(|| {
                    let mut buf = Buf::new();
                    let mut mine: Part = Vec::new();
                    loop {
                        let c = next.fetch_add(1, Ordering::Relaxed);
                        if c >= nchunks {
                            break;
                        }
                        let mut lists = Vec::new();
                        for &d in &dirs[c * CHUNK..((c + 1) * CHUNK).min(dirs.len())] {
                            let mut l: Vec<(u32, u8, Vec<u8>)> = Vec::new();
                            let mut bad = None;
                            let r = self.sv.read_dir_owned(btrfs_ino(d), threads, &mut buf).map(|entries| {
                                l.reserve_exact(entries.len());
                                for e in entries {
                                    if e.name.len() > 255 {
                                        continue;
                                    }
                                    let t = if (1..=7).contains(&e.ftype) { e.ftype } else { ft::UNKNOWN };
                                    if e.subvolume {
                                        l.push((NESTED, ft::DIR, e.name));
                                    } else if let Some(i) = index_ino(e.ino) {
                                        l.push((i, t, e.name));
                                    } else {
                                        bad = Some(e.ino);
                                    }
                                }
                            });
                            if let Err(e) = r {
                                // A directory deleted while we were reading simply has no entries.
                                if e.raw_os_error() != Some(libc::ENOENT) {
                                    *err.lock().unwrap() = Some(format!("tree search failed: {e}"));
                                }
                            }
                            if let Some(i) = bad {
                                *err.lock().unwrap() = Some(format!("inode number {i} does not fit the index"));
                            }
                            lists.push(l);
                        }
                        mine.push((c, lists));
                    }
                    parts.lock().unwrap().extend(mine);
                });
            }
        });
        if let Some(e) = err.into_inner().unwrap() {
            return Err(e);
        }
        let mut parts = parts.into_inner().unwrap();
        parts.sort_unstable_by_key(|p| p.0);
        let lists: Vec<Vec<(u32, u8, Vec<u8>)>> = parts.into_iter().flat_map(|p| p.1).collect();
        let subdirs: Vec<u32> = lists.iter().flatten().filter(|e| e.1 == ft::DIR && e.0 != NESTED).map(|e| e.0).collect();
        Ok((DirRead::from_lists(&lists), subdirs))
    }
}

fn kids_of(dr: &DirRead, i: usize) -> Vec<Kid> {
    (dr.start[i] as usize..dr.start[i + 1] as usize)
        .map(|e| Kid { ino: dr.ino[e], ftype: dr.ftype[e], name: dr.name(e).into() })
        .collect()
}

impl Snapshot {
    /// Full scan: breadth-first from the subvolume's root directory.
    pub fn build_btrfs(src: &BtrfsSrc, threads: usize) -> Result<(Snapshot, Report), String> {
        let t = Instant::now();
        // The cursor is taken first: anything that changes while we scan is stamped with
        // this transaction or a later one, and the next catch-up searches from it.
        let generation = src.sv.generation().map_err(|e| e.to_string())?;
        let st = src.state(generation, now_secs());
        let mut rounds: Vec<(Vec<u32>, DirRead)> = Vec::new();
        let mut seen: HashSet<u32> = HashSet::from([ROOT_INO]);
        let mut frontier = vec![ROOT_INO];
        let mut total = 0usize;
        while !frontier.is_empty() {
            let (dr, subdirs) = src.read_many(&frontier, threads)?;
            total += frontier.len();
            let next: Vec<u32> = subdirs.into_iter().filter(|d| seen.insert(*d)).collect();
            rounds.push((frontier, dr));
            frontier = next;
        }
        let mut items: Vec<(Meta, Kids)> = Vec::with_capacity(total);
        for (dirs, dr) in &rounds {
            for (i, &ino) in dirs.iter().enumerate() {
                items.push((Meta { ino, gen: 0, mtime: 0, ctime: 0 }, Kids::Read(dr, i)));
            }
        }
        let snap = Snapshot::new(Base::owned(assemble(items), src.uuid(), new_gen(), st));
        let rep = Report { mode: "full build".into(), dirs_reread: total, elapsed: t.elapsed(), ..Default::default() };
        Ok((snap, rep))
    }

    /// Brings the index up to the live tree: re-reads every directory whose inode was
    /// written since the saved transaction and differs from the state we recorded.
    pub fn catch_up_btrfs(&self, src: &BtrfsSrc, threads: usize) -> Result<(Report, Option<Delta>), String> {
        let t = Instant::now();
        let from = self.st.txg;
        let now = src.sv.generation().map_err(|e| e.to_string())?;
        if !self.st.jvalid || now < from {
            return Err("the filesystem is at an older transaction than the index".into());
        }
        let mut rep = Report { mode: "transaction cursor".into(), txns: (now - from).min(u32::MAX as u64) as u32, ..Default::default() };
        // `from` itself may still have been open when we last looked (btrfs can keep a
        // transaction open for minutes), so it is searched again. The inode's change
        // counter and timestamps tell us which of those directories we already have.
        let changed = src.sv.changed_dirs(from, &mut Buf::new()).map_err(|e| format!("tree search failed: {e}"))?;
        rep.logged_blocks = changed.len();
        let mut todo: Vec<(u32, Meta)> = Vec::new();
        for c in changed {
            let ino = index_ino(c.ino).ok_or_else(|| format!("inode number {} does not fit the index", c.ino))?;
            let meta = Meta { ino, gen: c.version as u32, mtime: c.mtime_ns, ctime: c.ctime_ns };
            if self.meta(ino) != Some(meta) {
                todo.push((ino, meta));
            }
        }
        let mut delta = Delta { st: src.state(now, now_secs()), ..Default::default() };
        let mut seen: HashSet<u32> = todo.iter().map(|t| t.0).collect();
        while !todo.is_empty() {
            let inos: Vec<u32> = todo.iter().map(|t| t.0).collect();
            let (dr, subdirs) = src.read_many(&inos, threads)?;
            for (i, (_, meta)) in todo.iter().enumerate() {
                delta.dirs.push(OvDir { meta: *meta, kids: kids_of(&dr, i) });
            }
            // A listed directory we have never seen (possible if it appeared while the
            // index was being built) is read too. Its state is unknown: zeros make the
            // next change to it look new.
            todo = subdirs
                .into_iter()
                .filter(|d| self.dir(*d).is_none() && seen.insert(*d))
                .map(|d| (d, Meta { ino: d, gen: 0, mtime: 0, ctime: 0 }))
                .collect();
        }
        // Deleted directories. btrfs gives no signal for them (their inode is simply
        // gone), and a stale one would keep claiming its old children: a directory that
        // was moved out before its parent was deleted would then have two parents in the
        // index. So: a subdirectory that a re-read directory used to list, that nothing
        // re-read lists now, and whose inode no longer exists, is gone, with whatever is
        // still listed under it.
        let listed: HashSet<u32> =
            delta.dirs.iter().flat_map(|d| d.kids.iter()).filter(|k| k.ftype == ft::DIR && k.ino != NESTED).map(|k| k.ino).collect();
        let mut gone: Vec<u32> = Vec::new();
        for od in &delta.dirs {
            if let Some(d) = self.dir(od.meta.ino) {
                self.for_kids(d, |ino, t, _| {
                    if t == ft::DIR && ino != NESTED && !listed.contains(&ino) {
                        gone.push(ino);
                    }
                });
            }
        }
        let mut buf = Buf::new();
        let mut checked: HashSet<u32> = HashSet::new();
        while let Some(ino) = gone.pop() {
            if !checked.insert(ino) || listed.contains(&ino) {
                continue;
            }
            let Some(d) = self.dir(ino) else { continue };
            if src.sv.inode_exists(btrfs_ino(ino), &mut buf).map_err(|e| format!("tree search failed: {e}"))? {
                continue;
            }
            delta.removed.push(ino);
            self.for_kids(d, |c, t, _| {
                if t == ft::DIR && c != NESTED {
                    gone.push(c);
                }
            });
        }
        // A removal and a re-read of the same directory can't both be meant.
        let reread: HashSet<u32> = delta.dirs.iter().map(|d| d.meta.ino).collect();
        delta.removed.retain(|r| !reread.contains(r));
        rep.dirs_reread = delta.dirs.len();
        rep.dirs_removed = delta.removed.len();
        rep.elapsed = t.elapsed();
        if delta.is_empty() && now == from {
            rep.mode = "transaction cursor: nothing changed".into();
            return Ok((rep, None));
        }
        Ok((rep, Some(delta)))
    }

    /// Directory entries that are other subvolumes: `(directory, entry name)` pairs.
    pub fn nested_subvolumes(&self) -> Vec<(u32, Vec<u8>)> {
        let mut out = Vec::new();
        let b = &self.base;
        if b.ino().contains(&NESTED) {
            for (i, r) in b.dirs().iter().enumerate() {
                if self.dir(r.ino).is_some_and(|d| matches!(d, D::B(_))) {
                    for e in b.children(i) {
                        if b.ino()[e] == NESTED {
                            out.push((r.ino, b.name(e).to_vec()));
                        }
                    }
                }
            }
        }
        for (&ino, od) in &self.ov.dirs {
            for k in od.kids.iter().filter(|k| k.ino == NESTED) {
                out.push((ino, k.name.to_vec()));
            }
        }
        out
    }
}
