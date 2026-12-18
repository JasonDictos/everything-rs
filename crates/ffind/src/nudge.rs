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

/// Socket of the nudge helper, if this process (or its parent) started one.
static HELPER: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Makes the filesystem commit: `zpool sync` for a pool, a metadata-only transaction
/// commit on btrfs, `syncfs` otherwise. Blocks until it is done.
///
/// # Safety
/// Runs raw syscalls and may fork and exec; call it in a process that is about to exit.
unsafe fn commit(path: &std::ffi::CStr, pool: Option<&std::ffi::CStr>, btrfs: bool) {
    // Tests: a commit that is slow to start, as on a busy disk. It then includes changes
    // made after the search (or poll) that asked for it began.
    if let Some(ms) = std::env::var("FFIND_TEST_SLOW_COMMIT_MS").ok().and_then(|v| v.parse().ok()) {
        std::thread::sleep(Duration::from_millis(ms));
    }
    if let Some(pool) = pool {
        let pid = libc::fork();
        if pid == 0 {
            let argv = [c"zpool".as_ptr(), c"sync".as_ptr(), pool.as_ptr(), std::ptr::null()];
            for b in [c"/usr/sbin/zpool", c"/sbin/zpool", c"/usr/local/sbin/zpool", c"/usr/bin/zpool"] {
                libc::execv(b.as_ptr(), argv.as_ptr());
            }
            libc::_exit(127);
        }
        let mut st = 0;
        libc::waitpid(pid, &mut st, 0);
        return;
    }
    let fd = libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC);
    if fd >= 0 {
        // BTRFS_IOC_START_SYNC starts a commit and returns its transaction id;
        // BTRFS_IOC_WAIT_SYNC waits for that transaction.
        let mut transid: u64 = 0;
        let committed = btrfs
            && libc::ioctl(fd, 0x8008_9418u32 as _, &mut transid as *mut u64) == 0
            && libc::ioctl(fd, 0x4008_9416u32 as _, &mut transid as *mut u64) == 0;
        if !committed {
            libc::syncfs(fd);
        }
        libc::close(fd);
    }
}

/// The helper's loop. Commits are grouped: there is never more than one running per
/// filesystem, and requests that arrive meanwhile all share the next one. (They can't
/// share the running one: it may have started before the change the caller wants to
/// see.) So however many searches ask, commits don't pile up.
fn serve_commits(listener: std::os::unix::net::UnixListener) -> ! {
    use std::io::{Read, Write};
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::os::unix::net::UnixStream;
    struct Target {
        /// Becomes readable (end of file) when the running commit is done.
        done: std::fs::File,
        waiting: Vec<UnixStream>,
        next: Vec<UnixStream>,
    }
    fn start(req: &[u8], listener: &std::os::unix::net::UnixListener) -> Option<std::fs::File> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: plain syscalls in a single-threaded process; the child commits and exits.
        unsafe {
            if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
                return None;
            }
            let pid = libc::fork();
            if pid == 0 {
                libc::signal(libc::SIGCHLD, libc::SIG_DFL);
                libc::close(listener.as_raw_fd());
                if let Some((&kind, arg)) = req.split_first() {
                    if let Ok(arg) = CString::new(arg.to_vec()) {
                        commit(&arg, (kind == b'z').then_some(&*arg), kind == b'b');
                    }
                }
                libc::_exit(0);
            }
            libc::close(fds[1]);
            let done = std::fs::File::from_raw_fd(fds[0]);
            (pid > 0).then_some(done)
        }
    }
    fn answer(conns: Vec<UnixStream>) {
        for mut c in conns {
            let _ = c.write_all(&[1]);
        }
    }
    let mut targets: std::collections::HashMap<Vec<u8>, Target> = std::collections::HashMap::new();
    loop {
        let keys: Vec<Vec<u8>> = targets.keys().cloned().collect();
        let mut pfds = vec![libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        pfds.extend(keys.iter().map(|k| libc::pollfd { fd: targets[k].done.as_raw_fd(), events: libc::POLLIN, revents: 0 }));
        // SAFETY: a valid array of our own descriptors.
        if unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) } <= 0 {
            continue;
        }
        for (k, p) in keys.iter().zip(&pfds[1..]) {
            if p.revents == 0 {
                continue;
            }
            let Some(t) = targets.remove(k) else { continue };
            answer(t.waiting);
            if !t.next.is_empty() {
                match start(k, &listener) {
                    Some(done) => {
                        targets.insert(k.clone(), Target { done, waiting: t.next, next: Vec::new() });
                    }
                    None => answer(t.next),
                }
            }
        }
        if pfds[0].revents == 0 {
            continue;
        }
        let Ok((mut c, _)) = listener.accept() else { continue };
        // Only root (the daemon's workers) can connect: the socket is 0600.
        let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
        let mut req = Vec::new();
        let _ = (&mut c).take(4096).read_to_end(&mut req);
        match targets.get_mut(&req) {
            Some(t) => t.next.push(c),
            None => match start(&req, &listener) {
                Some(done) => {
                    targets.insert(req, Target { done, waiting: vec![c], next: Vec::new() });
                }
                None => answer(vec![c]),
            },
        }
    }
}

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
        // In the daemon's query workers a fork copies a large process: ask the small
        // helper started by `start_helper` instead.
        if let Some(sock) = HELPER.get() {
            let (kind, arg) = match zpool {
                Some(pool) => (b'z', pool.as_bytes()),
                None if btrfs => (b'b', point.as_os_str().as_bytes()),
                None => (b's', point.as_os_str().as_bytes()),
            };
            if let Some(n) = Nudge::via_helper(sock, kind, arg) {
                return Some(n);
            }
        }
        let path = CString::new(point.as_os_str().as_bytes()).ok()?;
        let pool = zpool.and_then(|p| CString::new(p).ok());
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
                commit(&path, pool.as_deref(), btrfs);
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

    fn via_helper(sock: &Path, kind: u8, arg: &[u8]) -> Option<Nudge> {
        use std::io::Write;
        use std::os::unix::io::IntoRawFd;
        let started = Instant::now();
        let mut c = std::os::unix::net::UnixStream::connect(sock).ok()?;
        c.write_all(&[kind]).ok()?;
        c.write_all(arg).ok()?;
        c.shutdown(std::net::Shutdown::Write).ok()?;
        // The helper writes one byte when the commit is done, like the pipe above.
        Some(Nudge { fd: c.into_raw_fd(), started, outcome: std::sync::Mutex::new(None) })
    }

    /// Starts the nudge helper: a small process that runs commit requests sent to
    /// `sock`, one forked child per request. Call it early, while this process is still
    /// small, and before any thread exists. The helper exits when this process does.
    pub fn start_helper(sock: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::remove_file(sock);
        let listener = std::os::unix::net::UnixListener::bind(sock)?;
        std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600))?;
        // SAFETY: single-threaded; the child only serves requests and never returns.
        unsafe {
            match libc::fork() {
                0 => {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
                    // Request children are reaped by the kernel.
                    libc::signal(libc::SIGCHLD, libc::SIG_IGN);
                    serve_commits(listener)
                }
                pid if pid > 0 => {
                    let _ = HELPER.set(sock.to_path_buf());
                    Ok(())
                }
                _ => Err(std::io::Error::last_os_error()),
            }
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
