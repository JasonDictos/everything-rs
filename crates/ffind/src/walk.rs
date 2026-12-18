//! Fallback for filesystems without an index: a parallel `getdents` walk, the same work
//! `find` does but spread across threads.
//! It never follows symlinks and never descends into another mount
//! (other mounts are separate sources, or skipped).
//!
//! Scheduling: each worker walks depth-first from its own local stack and only shares
//! work with the global queue when some worker is idle, so the shared lock is rarely touched.

use crate::glob::Pattern;
use crate::out::{ft, Batch, Sink};
use std::collections::HashSet;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

struct Shared {
    queue: Mutex<(Vec<PathBuf>, bool)>, // (work, done)
    cv: Condvar,
    idle: AtomicUsize,
    threads: usize,
}

impl Shared {
    /// Blocks until work is available; `None` when the walk is finished.
    fn take(&self) -> Option<PathBuf> {
        let mut g = self.queue.lock().unwrap();
        loop {
            if let Some(p) = g.0.pop() {
                return Some(p);
            }
            if g.1 {
                return None;
            }
            let idle = self.idle.fetch_add(1, Ordering::SeqCst) + 1;
            if idle == self.threads {
                g.1 = true;
                self.cv.notify_all();
                return None;
            }
            g = self.cv.wait(g).unwrap();
            self.idle.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn share(&self, local: &mut Vec<PathBuf>) {
        let n = local.len() / 2;
        if n == 0 {
            return;
        }
        let mut g = self.queue.lock().unwrap();
        g.0.extend(local.drain(..n));
        drop(g);
        self.cv.notify_all();
    }
}

pub fn walk(
    root: PathBuf,
    recursive: bool,
    prune: &HashSet<PathBuf>,
    pat: &Pattern,
    sink: &Sink,
    threads: usize,
) {
    let threads = if recursive { threads.max(1) } else { 1 };
    let sh = Shared {
        queue: Mutex::new((vec![root], false)),
        cv: Condvar::new(),
        idle: AtomicUsize::new(0),
        threads,
    };
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let mut batch = Batch::new(sink);
                let mut path = Vec::<u8>::new();
                let mut local: Vec<PathBuf> = Vec::new();
                let mut last_flush = std::time::Instant::now();
                loop {
                    let dir = match local.pop() {
                        Some(d) => d,
                        None => match sh.take() {
                            Some(d) => d,
                            None => break,
                        },
                    };
                    if batch.stopped() {
                        local.clear();
                        continue;
                    }
                    if let Ok(rd) = std::fs::read_dir(&dir) {
                        let db = dir.as_os_str().as_bytes();
                        for e in rd.flatten() {
                            let name = e.file_name();
                            let nb = name.as_bytes();
                            let t = e.file_type().map(ft::from_std).unwrap_or(ft::UNKNOWN);
                            if recursive && t == ft::DIR {
                                let child = e.path();
                                if !prune.contains(&child) {
                                    local.push(child);
                                }
                            }
                            if !pat.match_name(nb) {
                                continue;
                            }
                            path.clear();
                            path.extend_from_slice(db);
                            if db != b"/" {
                                path.push(b'/');
                            }
                            path.extend_from_slice(nb);
                            if pat.needs_path() && !pat.match_path(&path) {
                                continue;
                            }
                            batch.add(&path, t);
                        }
                    }
                    if sh.idle.load(Ordering::Relaxed) > 0 && local.len() > 1 {
                        sh.share(&mut local);
                    }
                    // Keep results streaming even when a walk is slow.
                    if last_flush.elapsed() >= std::time::Duration::from_millis(20) {
                        batch.flush();
                        last_flush = std::time::Instant::now();
                    }
                }
                batch.flush();
            });
        }
    });
}
