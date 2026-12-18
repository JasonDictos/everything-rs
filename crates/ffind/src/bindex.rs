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

use crate::index::{assemble, new_gen, now_secs, Base, Delta, DirPatch, Kid, Kids, Meta, OvDir, Report, Snapshot, State, D, ROOT_INO};
use std::collections::HashMap;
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
        type Part = Vec<(usize, Vec<Vec<(u32, u8, u32, Vec<u8>)>>)>;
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
                            let mut l: Vec<(u32, u8, u32, Vec<u8>)> = Vec::new();
                            let mut bad = None;
                            let r = self.sv.read_dir_owned(btrfs_ino(d), threads, &mut buf).map(|entries| {
                                l.reserve_exact(entries.len());
                                for e in entries {
                                    if e.name.len() > 255 {
                                        continue;
                                    }
                                    let t = if (1..=7).contains(&e.ftype) { e.ftype } else { ft::UNKNOWN };
                                    // The tag is the entry's index number in the directory.
                                    let Ok(tag) = u32::try_from(e.index) else {
                                        bad = Some(e.index);
                                        continue;
                                    };
                                    if e.subvolume {
                                        l.push((NESTED, ft::DIR, tag, e.name));
                                    } else if let Some(i) = index_ino(e.ino) {
                                        l.push((i, t, tag, e.name));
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
                                *err.lock().unwrap() = Some(format!("inode or index number {i} does not fit the index"));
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
        let lists: Vec<Vec<(u32, u8, u32, Vec<u8>)>> = parts.into_iter().flat_map(|p| p.1).collect();
        let subdirs: Vec<u32> = lists.iter().flatten().filter(|e| e.1 == ft::DIR && e.0 != NESTED).map(|e| e.0).collect();
        Ok((DirRead::from_lists(&lists), subdirs))
    }
}

fn kids_of(dr: &DirRead, i: usize) -> Vec<Kid> {
    (dr.start[i] as usize..dr.start[i + 1] as usize)
        .map(|e| Kid { ino: dr.ino[e], ftype: dr.ftype[e], tag: dr.tag[e], name: dr.name(e).into() })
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
        let mut cand: Vec<(u32, Meta, u64)> = Vec::new();
        for c in changed {
            let ino = index_ino(c.ino).ok_or_else(|| format!("inode number {} does not fit the index", c.ino))?;
            let meta = Meta { ino, gen: c.version as u32, mtime: c.mtime_ns, ctime: c.ctime_ns };
            if self.meta(ino) == Some(meta) {
                continue;
            }
            // A directory the index already has can be updated entry by entry.
            if self.dir(ino).is_some_and(|d| self.tags_known(d)) {
                cand.push((ino, meta, c.size));
            } else {
                todo.push((ino, meta));
            }
        }
        let mut delta = Delta { st: src.state(now, now_secs()), ..Default::default() };
        // Directory inodes that an entry-level update saw removed from their parent.
        let mut unlisted: Vec<u32> = Vec::new();
        {
            let next = AtomicUsize::new(0);
            type Done = (usize, Result<Option<(DirPatch, usize, Vec<u32>)>, String>);
            let done: Mutex<Vec<Done>> = Mutex::new(Vec::new());
            std::thread::scope(|s| {
                for _ in 0..threads.clamp(1, cand.len().max(1)) {
                    s.spawn(|| {
                        let mut buf = Buf::new();
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let Some(&(ino, meta, size)) = cand.get(i) else { break };
                            let r = self.patch_btrfs_dir(src, ino, meta, size, from, &mut buf);
                            done.lock().unwrap().push((i, r));
                        }
                    });
                }
            });
            for (i, r) in done.into_inner().unwrap() {
                match r? {
                    Some((p, pieces, dirs_gone)) => {
                        rep.dirs_patched += 1;
                        rep.pieces_read += pieces;
                        unlisted.extend(dirs_gone);
                        delta.patches.push(p);
                    }
                    // The check against the directory's size failed, or something
                    // didn't fit: read it whole.
                    None => todo.push((cand[i].0, cand[i].1)),
                }
            }
        }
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
        let listed: HashSet<u32> = delta
            .dirs
            .iter()
            .flat_map(|d| d.kids.iter())
            .chain(delta.patches.iter().flat_map(|p| p.added.iter()))
            .filter(|k| k.ftype == ft::DIR && k.ino != NESTED)
            .map(|k| k.ino)
            .collect();
        let mut gone: Vec<u32> = unlisted;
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

    /// Works out the entry-level change to one directory from the tree leaves written
    /// since transaction `from`, without reading the rest of it.
    ///
    /// - Every entry in such a leaf is compared with the index's entry of the same index
    ///   number: new ones are added, changed ones replaced.
    /// - A deletion leaves no item behind, but it rewrites the leaf it was in, so the
    ///   deleted entry's surviving neighbours show up. Wherever the index has entries
    ///   between two neighbours, one probe for the next existing index number says
    ///   whether they are gone.
    /// - btrfs keeps a directory's size at twice the total length of its names. If the
    ///   patched listing doesn't add up to the size in the inode, something was missed
    ///   (a leaf left with none of this directory's entries, say): `None`, and the
    ///   caller reads the directory whole.
    #[allow(clippy::type_complexity)]
    fn patch_btrfs_dir(&self, src: &BtrfsSrc, ino: u32, meta: Meta, size: u64, from: u64, buf: &mut Buf) -> Result<Option<(DirPatch, usize, Vec<u32>)>, String> {
        let Some(d) = self.dir(ino) else { return Ok(None) };
        let mut old: HashMap<u32, (&[u8], u32, u8)> = HashMap::new();
        let (mut count, mut sum) = (0usize, 0u64);
        self.for_kids_tagged(d, |kino, t, name, tag| {
            old.insert(tag, (name, kino, t));
            count += 1;
            sum += 2 * name.len() as u64;
        });
        if old.len() != count {
            return Ok(None);
        }
        let mut items: Vec<Kid> = Vec::new();
        let mut fits = true;
        src.sv
            .changed_entries(btrfs_ino(ino), from, buf, |e| {
                let t = if (1..=7).contains(&e.ftype) { e.ftype } else { ft::UNKNOWN };
                let (kid, t) = if e.subvolume { (Some(NESTED), ft::DIR) } else { (index_ino(e.ino), t) };
                match (kid, u32::try_from(e.index)) {
                    (Some(kid), Ok(tag)) if e.name.len() <= 255 => items.push(Kid { ino: kid, ftype: t, tag, name: e.name.into() }),
                    _ => fits = false,
                }
            })
            .map_err(|e| format!("tree search failed: {e}"))?;
        if !fits {
            return Ok(None);
        }
        let mut pieces = 1usize;
        let mut removed: Vec<Box<[u8]>> = Vec::new();
        let mut dirs_gone: Vec<u32> = Vec::new();
        let mut added: Vec<Kid> = Vec::new();
        let mut drop_old = |tag: u32, removed: &mut Vec<Box<[u8]>>, sum: &mut u64| {
            if let Some(&(name, kino, t)) = old.get(&tag) {
                removed.push(name.into());
                *sum -= 2 * name.len() as u64;
                if t == ft::DIR && kino != NESTED {
                    dirs_gone.push(kino);
                }
            }
        };
        for k in &items {
            match old.get(&k.tag) {
                Some(&(name, kino, t)) if name == &*k.name && kino == k.ino && t == k.ftype => {}
                _ => {
                    drop_old(k.tag, &mut removed, &mut sum);
                    sum += 2 * k.name.len() as u64;
                    added.push(k.clone());
                }
            }
        }
        // Index numbers the index has but the changed leaves didn't show: still there
        // in an unchanged leaf, or deleted.
        let shown: HashSet<u32> = items.iter().map(|k| k.tag).collect();
        let mut maybe: Vec<u32> = old.keys().copied().filter(|t| !shown.contains(t)).collect();
        maybe.sort_unstable();
        // Probes are cheap but not free: past this many the directory is read whole.
        const MAX_PROBES: usize = 512;
        let mut probe = |from: u64, pieces: &mut usize| -> Result<Option<u64>, String> {
            *pieces += 1;
            src.sv.index_at_or_after(btrfs_ino(ino), from, buf).map_err(|e| format!("tree search failed: {e}"))
        };
        // Walks down from a shown entry over the unseen index numbers just below it. A
        // deleted entry that was the first of this directory's in its leaf has no
        // shown entry before it, only after. Stops at the first one that still exists.
        macro_rules! look_below {
            ($slice:expr) => {
                for &c in $slice.iter().rev() {
                    if pieces > MAX_PROBES {
                        return Ok(None);
                    }
                    if probe(c as u64, &mut pieces)? == Some(c as u64) {
                        break;
                    }
                    drop_old(c, &mut removed, &mut sum);
                }
            };
        }
        if let Some(first) = items.first() {
            let lo = maybe.partition_point(|&c| c < first.tag);
            look_below!(maybe[..lo]);
        }
        for (j, k) in items.iter().enumerate() {
            let next_shown = items.get(j + 1).map(|n| n.tag as u64);
            let upper = next_shown.unwrap_or(u64::MAX);
            let lo = maybe.partition_point(|&c| c <= k.tag);
            let hi = maybe.partition_point(|&c| (c as u64) < upper);
            if lo >= hi {
                continue;
            }
            if pieces > MAX_PROBES {
                return Ok(None);
            }
            // Nothing exists between this entry and the next index number in the tree.
            let limit = probe(k.tag as u64 + 1, &mut pieces)?.unwrap_or(u64::MAX).min(upper);
            let cut = lo + maybe[lo..hi].partition_point(|&c| (c as u64) < limit);
            for &c in &maybe[lo..cut] {
                drop_old(c, &mut removed, &mut sum);
            }
            // What remains up to the next shown entry: check from that entry downwards.
            if next_shown.is_some() {
                look_below!(maybe[cut..hi]);
            }
        }
        if sum != size {
            return Ok(None);
        }
        // A directory entry replaced under the same name isn't gone.
        let kept: HashSet<u32> = added.iter().filter(|k| k.ftype == ft::DIR).map(|k| k.ino).collect();
        dirs_gone.retain(|i| !kept.contains(i));
        Ok(Some((DirPatch { meta, removed, added }, pieces, dirs_gone)))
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
