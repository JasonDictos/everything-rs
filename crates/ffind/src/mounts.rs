//! Mount table (`/proc/self/mountinfo`) and filesystem classification.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Mount {
    pub dev: (u32, u32),
    /// Path inside the filesystem that is mounted here ("/" unless a bind mount).
    pub root: PathBuf,
    pub point: PathBuf,
    pub fstype: String,
    pub source: String,
    /// btrfs: the mounted subvolume's id and path. One btrfs filesystem shows the same
    /// device number for every subvolume, so these tell its mounts apart.
    pub subvol: Option<(u64, PathBuf)>,
}

impl Mount {
    /// Identifies the filesystem (for btrfs: the subvolume) this mount shows. Two
    /// mounts with the same id show the same files.
    pub fn fs_id(&self) -> (u32, u32, String) {
        match &self.subvol {
            Some((id, _)) => (self.dev.0, self.dev.1, format!("{}#{id}", self.source)),
            None => (self.dev.0, self.dev.1, self.source.clone()),
        }
    }

    /// True if this mount shows a subdirectory, not the whole filesystem or subvolume.
    pub fn is_partial(&self) -> bool {
        match &self.subvol {
            Some((_, path)) => &self.root != path,
            None => self.root != Path::new("/"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// ext2/3/4: indexed from raw metadata.
    Ext4,
    /// ZFS: indexed from the pool's devices, following transaction groups.
    Zfs,
    /// btrfs: indexed through the kernel's tree-search ioctl, following transaction ids.
    Btrfs,
    /// A real local filesystem we don't parse: walked like `find`.
    Local,
    /// Pseudo, volatile, image or remote filesystems: only searched when the given
    /// path is inside them.
    Skip,
}

pub fn class(fstype: &str) -> Class {
    match fstype {
        "ext2" | "ext3" | "ext4" => Class::Ext4,
        "zfs" => Class::Zfs,
        "btrfs" => Class::Btrfs,
        "proc" | "sysfs" | "devtmpfs" | "devpts" | "tmpfs" | "ramfs" | "cgroup" | "cgroup2"
        | "securityfs" | "debugfs" | "tracefs" | "pstore" | "bpf" | "mqueue" | "hugetlbfs"
        | "configfs" | "fusectl" | "autofs" | "binfmt_misc" | "efivarfs" | "nsfs"
        | "rpc_pipefs" | "nfsd" | "selinuxfs" | "squashfs" | "overlay" | "iso9660" | "udf" | "nfs"
        | "nfs4" | "cifs" | "smb3" | "9p" | "virtiofs" | "afs" | "ceph" => Class::Skip,
        t if t.starts_with("fuse.") && t != "fuse.fuse2fs" => Class::Skip,
        _ => Class::Local,
    }
}

/// Like [`class`], but by mount: the tmpfs mounts people keep files in (`/tmp`,
/// `/dev/shm`) are searched like local disks; the rest are system plumbing.
pub fn class_of(m: &Mount) -> Class {
    if m.fstype == "tmpfs" && ["/tmp", "/dev/shm", "/var/tmp"].iter().any(|p| m.point == Path::new(p)) {
        return Class::Local;
    }
    class(&m.fstype)
}

/// `subvolid=` and `subvol=` from a btrfs mount's options.
fn btrfs_subvol(opts: &str) -> Option<(u64, PathBuf)> {
    let mut id = None;
    let mut path = None;
    for o in opts.split(',') {
        if let Some(v) = o.strip_prefix("subvolid=") {
            id = v.parse().ok();
        } else if let Some(v) = o.strip_prefix("subvol=") {
            path = Some(unescape(v));
        }
    }
    Some((id?, path?))
}

fn unescape(s: &str) -> PathBuf {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            let v = ((b[i + 1] - b'0') as u32 * 64 + (b[i + 2] - b'0') as u32 * 8 + (b[i + 3] - b'0') as u32) as u8;
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    PathBuf::from(OsString::from_vec(out))
}

/// Visible mounts. Where several are stacked on one mountpoint, the last one wins.
pub fn read() -> Vec<Mount> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mut by_point: HashMap<PathBuf, usize> = HashMap::new();
    let mut out: Vec<Option<Mount>> = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        let Some(sep) = f.iter().position(|&x| x == "-") else { continue };
        if f.len() < 5 || f.len() < sep + 3 {
            continue;
        }
        let mut mm = f[2].split(':');
        let dev = (
            mm.next().and_then(|x| x.parse().ok()).unwrap_or(0),
            mm.next().and_then(|x| x.parse().ok()).unwrap_or(0),
        );
        let m = Mount {
            dev,
            root: unescape(f[3]),
            point: unescape(f[4]),
            fstype: f[sep + 1].to_string(),
            source: f[sep + 2].to_string(),
            subvol: if f[sep + 1] == "btrfs" { f.get(sep + 3).and_then(|o| btrfs_subvol(o)) } else { None },
        };
        if let Some(&old) = by_point.get(&m.point) {
            out[old] = None;
        }
        by_point.insert(m.point.clone(), out.len());
        out.push(Some(m));
    }
    out.into_iter().flatten().collect()
}

/// Component-wise "is `p` inside (or equal to) `base`".
pub fn is_under(p: &Path, base: &Path) -> bool {
    p.starts_with(base)
}

/// The mount whose mountpoint is the longest prefix of `path`.
pub fn containing<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    mounts
        .iter()
        .filter(|m| is_under(path, &m.point))
        .max_by_key(|m| m.point.as_os_str().len())
}

/// Mounts strictly below `path`.
pub fn below<'a>(mounts: &'a [Mount], path: &Path) -> Vec<&'a Mount> {
    mounts.iter().filter(|m| m.point != path && is_under(&m.point, path)).collect()
}

/// True for a device whose contents an ordinary user may control: removable media, USB
/// disks, loop devices (disk images) and network block devices. The indexers parse such
/// metadata as root, so they leave these alone: they are walked instead, unless
/// `FFIND_INDEX_REMOVABLE=1` says the admin trusts them.
pub fn user_controlled(m: &Mount) -> bool {
    if std::env::var_os("FFIND_INDEX_REMOVABLE").is_some_and(|v| v == "1") {
        return false;
    }
    // btrfs reports an anonymous device number: look at the source device instead.
    let (maj, min) = if m.source.starts_with("/dev/") {
        use std::os::unix::fs::MetadataExt;
        match std::fs::metadata(&m.source) {
            Ok(md) => {
                let r = md.rdev();
                (libc::major(r), libc::minor(r))
            }
            Err(_) => return true,
        }
    } else {
        m.dev
    };
    // loop, nbd
    if maj == 7 || maj == 43 {
        return true;
    }
    let sys = PathBuf::from(format!("/sys/dev/block/{maj}:{min}"));
    let Ok(real) = std::fs::canonicalize(&sys) else { return false };
    if real.components().any(|c| c.as_os_str().to_string_lossy().starts_with("usb")) {
        return true;
    }
    // A partition's "removable" flag lives on its disk.
    let flag = |p: &Path| std::fs::read_to_string(p.join("removable")).ok().map(|v| v.trim() == "1");
    flag(&real).or_else(|| real.parent().and_then(flag)).unwrap_or(false)
}

/// The block device node for a mount (`/dev/block/MAJ:MIN`, else the source).
pub fn device_path(m: &Mount) -> PathBuf {
    let p = PathBuf::from(format!("/dev/block/{}:{}", m.dev.0, m.dev.1));
    if p.exists() {
        p
    } else {
        PathBuf::from(&m.source)
    }
}
