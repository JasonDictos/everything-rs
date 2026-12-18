//! The daemon's query socket.
//!
//! The index holds every file name on the machine, so only root may read it. To let
//! others search it, the root daemon listens on a Unix socket that members of the
//! `ffind` group can open. It works like the `docker` group: join it and you see every
//! name; otherwise the kernel refuses the connection.
//!
//! A client sends its arguments, working directory, and its own stdout and stderr (as
//! file descriptors). For each connection the daemon forks a worker, which inherits the
//! loaded indexes and then becomes the calling user for good: uid, gid and groups, with
//! no way back. Only after that does it look at the arguments and search. So names come
//! from the index, but `stat` details and directory walks are the user's own.

use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};

pub const DEFAULT_SOCKET: &str = "/run/ffind.sock";
/// Who may search, like the `docker` group: members can open the socket and see every
/// file name on the machine, and nobody else can open it. `FFIND_GROUP` names another.
pub const DEFAULT_GROUP: &str = "ffind";

pub fn group_name() -> String {
    std::env::var("FFIND_GROUP").ok().filter(|g| !g.is_empty()).unwrap_or_else(|| DEFAULT_GROUP.into())
}
const MAGIC: &[u8] = b"FFIND1\0";
const MAX_MSG: usize = 128 << 10;
pub const MAX_WORKERS: usize = 64;
/// Queries one user may have running at once, so one user can't take every slot.
pub const MAX_PER_UID: usize = 8;
/// Queries that may wait for a worker, in total and per user. Beyond this they are refused.
pub const MAX_QUEUED: usize = 512;
pub const MAX_QUEUED_PER_UID: usize = 128;
/// A worker still running after this long is killed: a query whose reader stopped
/// reading would otherwise hold its slot (and a copy of the indexes) forever.
pub const WORKER_SECS: u32 = 900;
const SO_PEERGROUPS: libc::c_int = 59;

pub fn socket_path() -> PathBuf {
    std::env::var_os("FFIND_SOCKET").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET))
}

pub struct Request {
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub uid: libc::uid_t,
    pub gid: libc::gid_t,
    groups: Option<Vec<libc::gid_t>>,
    conn: RawFd,
}

fn sockaddr(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let b = path.as_os_str().as_bytes();
    // SAFETY: an all-zero sockaddr_un is valid.
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if b.len() >= a.sun_path.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "socket path too long"));
    }
    a.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (d, s) in a.sun_path.iter_mut().zip(b) {
        *d = *s as libc::c_char;
    }
    Ok((a, std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t))
}

fn new_socket() -> io::Result<RawFd> {
    // SEQPACKET: connection-oriented, and one send is one message.
    // SAFETY: plain syscall.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

/// Creates the listening socket. The kernel does the access control: the socket is
/// `root:ffind` with mode 0660, so only root and members of the group can connect. If the
/// group doesn't exist, only root can (and `false` is returned with the socket).
pub fn listen(path: &Path) -> io::Result<(RawFd, bool)> {
    let (addr, len) = sockaddr(path)?;
    let _ = std::fs::remove_file(path);
    let fd = new_socket()?;
    // SAFETY: valid fd and address.
    unsafe {
        // Closed to everyone else from the moment it exists.
        let old = libc::umask(0o177);
        let bound = libc::bind(fd, &addr as *const _ as *const libc::sockaddr, len);
        let err = io::Error::last_os_error();
        libc::umask(old);
        if bound != 0 {
            libc::close(fd);
            return Err(err);
        }
        let gid = std::ffi::CString::new(group_name()).ok().and_then(|n| {
            let g = libc::getgrnam(n.as_ptr());
            (!g.is_null()).then(|| (*g).gr_gid)
        });
        if let Some(gid) = gid {
            use std::os::unix::fs::PermissionsExt;
            std::os::unix::fs::chown(path, Some(0), Some(gid))?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
        }
        if libc::listen(fd, 64) != 0 {
            let e = io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        Ok((fd, gid.is_some()))
    }
}

/// Waits up to `timeout` for a client. Returns its connection.
pub fn accept(lfd: RawFd, timeout: std::time::Duration) -> Option<RawFd> {
    let mut pfd = libc::pollfd { fd: lfd, events: libc::POLLIN, revents: 0 };
    // SAFETY: plain syscalls on our own listening socket.
    unsafe {
        if libc::poll(&mut pfd, 1, timeout.as_millis().min(i32::MAX as u128) as i32) <= 0 {
            return None;
        }
        let c = libc::accept4(lfd, std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC);
        (c >= 0).then_some(c)
    }
}

/// The uid of the process at the other end of a connection.
pub fn peer_uid(c: RawFd) -> Option<libc::uid_t> {
    // SAFETY: getsockopt into a correctly sized struct.
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        (libc::getsockopt(c, libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred as *mut _ as *mut libc::c_void, &mut len) == 0).then_some(cred.uid)
    }
}

/// Reads one query from a connection and runs `handler` on it, in this process, with
/// stdout and stderr redirected to the caller's. Returns the exit code it sent back.
pub fn handle(c: RawFd, handler: impl FnOnce(Request) -> u8) -> u8 {
    // SAFETY: syscalls on our own descriptors, with buffers sized for them.
    unsafe {
        let tv = libc::timeval { tv_sec: 2, tv_usec: 0 };
        libc::setsockopt(c, libc::SOL_SOCKET, libc::SO_RCVTIMEO, &tv as *const _ as *const libc::c_void, std::mem::size_of_val(&tv) as u32);
        let mut buf = vec![0u8; MAX_MSG + 1];
        let mut cbuf = [0u8; 64];
        let mut iov = libc::iovec { iov_base: buf.as_mut_ptr() as *mut libc::c_void, iov_len: buf.len() };
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = cbuf.len() as _;
        let n = libc::recvmsg(c, &mut msg, libc::MSG_CMSG_CLOEXEC);
        if n <= 0 || n as usize > MAX_MSG || msg.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 {
            return 3;
        }
        let mut fds: Vec<RawFd> = Vec::new();
        let mut cm = libc::CMSG_FIRSTHDR(&msg);
        while !cm.is_null() {
            if (*cm).cmsg_level == libc::SOL_SOCKET && (*cm).cmsg_type == libc::SCM_RIGHTS {
                let count = ((*cm).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / std::mem::size_of::<RawFd>();
                let data = libc::CMSG_DATA(cm) as *const RawFd;
                for i in 0..count {
                    fds.push(std::ptr::read_unaligned(data.add(i)));
                }
            }
            cm = libc::CMSG_NXTHDR(&msg, cm);
        }
        let payload = &buf[..n as usize];
        if fds.len() != 2 || !payload.starts_with(MAGIC) || payload.last() != Some(&0) {
            return 3;
        }
        let mut parts = payload[MAGIC.len()..payload.len() - 1].split(|&b| b == 0);
        let cwd = PathBuf::from(OsStr::from_bytes(parts.next().unwrap_or(b"/")));
        let args: Vec<String> = parts.map(|a| String::from_utf8_lossy(a).into_owned()).collect();

        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        if libc::getsockopt(c, libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred as *mut _ as *mut libc::c_void, &mut len) != 0 {
            return 3;
        }
        let mut gbuf = vec![0 as libc::gid_t; 1024];
        let mut glen = (gbuf.len() * std::mem::size_of::<libc::gid_t>()) as libc::socklen_t;
        let groups = (libc::getsockopt(c, libc::SOL_SOCKET, SO_PEERGROUPS, gbuf.as_mut_ptr() as *mut libc::c_void, &mut glen) == 0).then(|| {
            gbuf.truncate(glen as usize / std::mem::size_of::<libc::gid_t>());
            gbuf
        });
        // From here on, output goes to the caller's own stdout and stderr.
        if libc::dup2(fds[0], 1) < 0 || libc::dup2(fds[1], 2) < 0 {
            return 3;
        }
        libc::close(fds[0]);
        libc::close(fds[1]);
        let code = handler(Request { args, cwd, uid: cred.uid, gid: cred.gid, groups, conn: c });
        libc::send(c, &code as *const u8 as *const libc::c_void, 1, libc::MSG_NOSIGNAL);
        code
    }
}

impl Request {
    /// Becomes the calling user, permanently. Must run while single-threaded.
    pub fn drop_privileges(&self) -> Result<(), String> {
        // SAFETY: credential syscalls; every result is checked.
        unsafe {
            let ok = match &self.groups {
                Some(g) => libc::setgroups(g.len(), g.as_ptr()) == 0,
                None => {
                    let pw = libc::getpwuid(self.uid);
                    !pw.is_null() && libc::initgroups((*pw).pw_name, self.gid) == 0
                }
            };
            if !ok || libc::setresgid(self.gid, self.gid, self.gid) != 0 || libc::setresuid(self.uid, self.uid, self.uid) != 0 {
                return Err(format!("could not switch to uid {}: {}", self.uid, io::Error::last_os_error()));
            }
            if libc::getuid() != self.uid || libc::geteuid() != self.uid || libc::getegid() != self.gid {
                return Err("privileges were not dropped".into());
            }
            if self.uid != 0 && libc::setuid(0) == 0 {
                return Err("privileges could be regained".into());
            }
            // The index stays mapped in this process: keep the user from reading our
            // memory through /proc or ptrace.
            libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        }
        Ok(())
    }

    /// Exits this worker as soon as the client goes away (Ctrl-C, closed terminal).
    pub fn exit_when_client_leaves(&self) {
        let c = self.conn;
        std::thread::spawn(move || {
            let mut pfd = libc::pollfd { fd: c, events: libc::POLLRDHUP, revents: 0 };
            // SAFETY: poll on our own socket.
            unsafe {
                while libc::poll(&mut pfd, 1, -1) < 0 {}
                libc::_exit(130);
            }
        });
    }
}

/// Sends a query to the daemon and waits for it to finish. `None` means the daemon
/// could not be used and nothing was printed: search locally instead. `denied` is set if
/// that is because the user isn't in the group.
pub fn client(path: &Path, args: &[String], denied: &mut bool) -> Option<u8> {
    let (addr, len) = sockaddr(path).ok()?;
    let cwd = std::env::current_dir().ok()?;
    let mut payload = MAGIC.to_vec();
    payload.extend_from_slice(cwd.as_os_str().as_bytes());
    payload.push(0);
    for a in args {
        if a.as_bytes().contains(&0) {
            return None;
        }
        payload.extend_from_slice(a.as_bytes());
        payload.push(0);
    }
    if payload.len() > MAX_MSG {
        return None;
    }
    let fd = new_socket().ok()?;
    // SAFETY: syscalls on our own socket, with a correctly sized control buffer.
    unsafe {
        if libc::connect(fd, &addr as *const _ as *const libc::sockaddr, len) != 0 {
            *denied = io::Error::last_os_error().raw_os_error() == Some(libc::EACCES);
            libc::close(fd);
            return None;
        }
        let pass: [RawFd; 2] = [1, 2];
        let space = libc::CMSG_SPACE(std::mem::size_of_val(&pass) as u32) as usize;
        let mut cbuf = vec![0u8; space];
        let mut iov = libc::iovec { iov_base: payload.as_mut_ptr() as *mut libc::c_void, iov_len: payload.len() };
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = space as _;
        let cm = libc::CMSG_FIRSTHDR(&msg);
        (*cm).cmsg_level = libc::SOL_SOCKET;
        (*cm).cmsg_type = libc::SCM_RIGHTS;
        (*cm).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(&pass) as u32) as _;
        std::ptr::copy_nonoverlapping(pass.as_ptr() as *const u8, libc::CMSG_DATA(cm), std::mem::size_of_val(&pass));
        if libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL) < 0 {
            libc::close(fd);
            return None;
        }
        // The worker now writes to our stdout directly; we only wait for its exit code.
        let mut code = 0u8;
        loop {
            let n = libc::recv(fd, &mut code as *mut u8 as *mut libc::c_void, 1, 0);
            if n == 1 {
                break;
            }
            if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            eprintln!("ffind: the daemon dropped the query (see: journalctl -u ffind)");
            code = 2;
            break;
        }
        libc::close(fd);
        Some(code)
    }
}

/// True if something is accepting connections on the socket.
pub fn probe(path: &Path) -> bool {
    let Ok((addr, len)) = sockaddr(path) else { return false };
    let Ok(fd) = new_socket() else { return false };
    // SAFETY: connect and close on our own socket.
    unsafe {
        let ok = libc::connect(fd, &addr as *const _ as *const libc::sockaddr, len) == 0;
        libc::close(fd);
        ok
    }
}
