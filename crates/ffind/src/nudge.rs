//! Commit nudge: closes the "≤5 s until jbd2 commits" freshness gap without a daemon.
//!
//! Before reading the journal, a detached grandchild process calls `syncfs()` on each
//! indexed filesystem, which makes ext4 commit the running transaction now. The main
//! process waits for it only up to a small budget. If writeback is heavy and the commit
//! takes longer, we continue with the last committed state, and the helper finishes (and
//! exits) on its own. It's a separate process, not a thread, so a slow `syncfs` can never
//! delay our own exit.
//!
//! `syncfs` needs no privileges. On an idle system it returns in a few milliseconds.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

pub struct Nudge {
    fd: libc::c_int,
    started: Instant,
    outcome: std::sync::Mutex<Option<Option<Duration>>>,
}

impl Nudge {
    /// Forks the helper. Call this before any other thread exists.
    pub fn start(point: &Path) -> Option<Nudge> {
        Nudge::spawn(point, None)
    }

    /// ZFS: `syncfs` only commits the intent log there, and the on-disk tree we read
    /// moves when the transaction group syncs. `zpool sync` forces that (needs root).
    pub fn start_zpool_sync(pool: &str) -> Option<Nudge> {
        Nudge::spawn(Path::new("/"), Some(pool))
    }

    /// btrfs: commit the running transaction without flushing file data first, which
    /// `syncfs` would do (slow on a busy disk, and not needed to see directory changes).
    /// Needs root; without it this falls back to `syncfs`.
    pub fn start_btrfs_commit(point: &Path) -> Option<Nudge> {
        Nudge::spawn_kind(point, None, true)
    }

    fn spawn(point: &Path, zpool: Option<&str>) -> Option<Nudge> {
        Nudge::spawn_kind(point, zpool, false)
    }

    fn spawn_kind(point: &Path, zpool: Option<&str>, btrfs: bool) -> Option<Nudge> {
        let path = CString::new(point.as_os_str().as_bytes()).ok()?;
        let pool = zpool.and_then(|p| CString::new(p).ok());
        let bins: Vec<CString> =
            ["/usr/sbin/zpool", "/sbin/zpool", "/usr/local/sbin/zpool", "/usr/bin/zpool"].iter().map(|b| CString::new(*b).unwrap()).collect();
        let (a0, a1) = (CString::new("zpool").unwrap(), CString::new("sync").unwrap());
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: plain syscalls. The child runs only async-signal-safe calls before _exit.
        unsafe {
            if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
                return None;
            }
            let started = Instant::now();
            let pid = libc::fork();
            if pid < 0 {
                libc::close(fds[0]);
                libc::close(fds[1]);
                return None;
            }
            if pid == 0 {
                // Intermediate child: fork the worker and exit at once so the worker is
                // reparented to init and never becomes our zombie.
                if libc::fork() != 0 {
                    libc::_exit(0);
                }
                libc::close(fds[0]);
                if let Some(pool) = &pool {
                    let pid = libc::fork();
                    if pid == 0 {
                        let argv = [a0.as_ptr(), a1.as_ptr(), pool.as_ptr(), std::ptr::null()];
                        for b in &bins {
                            libc::execv(b.as_ptr(), argv.as_ptr());
                        }
                        libc::_exit(127);
                    }
                    let mut st = 0;
                    libc::waitpid(pid, &mut st, 0);
                } else {
                    let fd = libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC);
                    if fd >= 0 {
                        // BTRFS_IOC_START_SYNC starts a commit and returns its transaction
                        // id; BTRFS_IOC_WAIT_SYNC waits for that transaction.
                        let mut transid: u64 = 0;
                        let committed = btrfs
                            && libc::ioctl(fd, 0x8008_9418u32 as _, &mut transid as *mut u64) == 0
                            && libc::ioctl(fd, 0x4008_9416u32 as _, &mut transid as *mut u64) == 0;
                        if !committed {
                            libc::syncfs(fd);
                        }
                    }
                }
                let b = 1u8;
                libc::write(fds[1], &b as *const u8 as *const libc::c_void, 1);
                libc::_exit(0);
            }
            libc::close(fds[1]);
            let mut status = 0;
            libc::waitpid(pid, &mut status, 0);
            Some(Nudge { fd: fds[0], started, outcome: std::sync::Mutex::new(None) })
        }
    }

    /// Waits until the commit finished or `deadline` passed. Returns the time the commit
    /// took, or `None` on timeout. Safe to call from several threads; it waits only once.
    pub fn wait(&self, deadline: Instant) -> Option<Duration> {
        let mut g = self.outcome.lock().unwrap();
        if let Some(o) = *g {
            return o;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        let mut pfd = libc::pollfd { fd: self.fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: valid pollfd for our own pipe.
        let r = unsafe { libc::poll(&mut pfd, 1, left.as_millis().min(i32::MAX as u128) as i32) };
        let o = (r > 0).then(|| self.started.elapsed());
        *g = Some(o);
        o
    }
}

impl Drop for Nudge {
    fn drop(&mut self) {
        // SAFETY: we own the read end.
        unsafe { libc::close(self.fd) };
    }
}
