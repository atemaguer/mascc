//! A file's identity: which file a path names now, so that one removed and made again at the same path is told from
//! the one that was there.
//!
//! The device and inode alone don't tell them apart on Linux: ext4 (and xfs, btrfs, tmpfs) gives the inode a removed
//! file freed to the next file made, often at once, so a directory removed and made again has the same `(dev, ino)`.
//! Two more signals change with every new file and never while a file lives (a write, a chmod, entries added to a
//! directory move neither):
//!
//! - its birth time (statx's `btime` on Linux, `st_birthtime` on macOS). On Linux it is taken from the kernel's coarse
//!   clock (a tick, 1 to 4 ms), so a file removed and made again within the same tick may have the same one.
//! - on Linux, its inode generation (`FS_IOC_GETVERSION`), which ext4, btrfs and others give each new inode, for NFS
//!   file handles to tell a reused inode from the one it was. Read through an open of the file: None where it can't be
//!   opened for reading (a socket) or the filesystem has none (tmpfs, overlayfs).
//!
//! macOS (APFS, HFS+) doesn't reuse inode numbers. Where Linux gives neither signal (a filesystem without birth times
//! or generations), a file removed and made again with its inode reused at once goes unnoticed:
//! [`tells_rebirth`] says whether a directory's filesystem tells.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::UNIX_EPOCH;

/// A file's identity: what [`of`] gives (two are the same file when they are equal).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
    /// Birth time, ns since the epoch (None: the filesystem keeps none).
    pub birth: Option<i128>,
    /// The inode's generation (Linux; None: not known).
    pub generation: Option<i64>,
}

impl FileId {
    /// Is `other` the same file as this one? A signal one of them lacks (a generation not read this time: too many
    /// files open, say) is not taken for a difference.
    pub fn same(&self, other: &FileId) -> bool {
        fn agree<T: PartialEq>(a: Option<T>, b: Option<T>) -> bool {
            a.zip(b).is_none_or(|(a, b)| a == b)
        }
        (self.dev, self.ino) == (other.dev, other.ino) && agree(self.birth, other.birth) && agree(self.generation, other.generation)
    }
}

/// The identity of the file at `p` that `m` describes (its metadata: [`std::fs::metadata`] or
/// [`std::fs::symlink_metadata`] of `p`).
pub fn of(p: &Path, m: &std::fs::Metadata) -> FileId {
    FileId { dev: m.dev(), ino: m.ino(), birth: birth(m), generation: generation(p, m) }
}

/// The birth time of the file `m` describes, in ns since the epoch (None: the filesystem keeps none).
pub fn birth(m: &std::fs::Metadata) -> Option<i128> {
    let t = m.created().ok()?;
    Some(match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    })
}

/// The generation of the inode at `p` (a regular file or directory, which `m` describes and which is opened for
/// reading; None for others, or where the filesystem has none).
#[cfg(target_os = "linux")]
fn generation(p: &Path, m: &std::fs::Metadata) -> Option<i64> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    if !(m.is_dir() || m.is_file()) {
        return None;
    }
    // O_NONBLOCK: never wait on what isn't a plain file after all (it changed since the stat).
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(p).ok()?;
    let fm = f.metadata().ok()?;
    if (fm.dev(), fm.ino()) != (m.dev(), m.ino()) {
        return None;
    }
    let mut g: libc::c_long = 0;
    // SAFETY: FS_IOC_GETVERSION writes at most a long through the pointer, to `g`, which lives across the call.
    let r = unsafe { libc::ioctl(f.as_raw_fd(), libc::FS_IOC_GETVERSION, &mut g as *mut libc::c_long) };
    // c_long is i64 on 64-bit Linux (the conversion is a no-op there) and i32 on 32-bit.
    #[allow(clippy::useless_conversion)]
    (r == 0).then_some(i64::from(g))
}

#[cfg(not(target_os = "linux"))]
fn generation(_: &Path, _: &std::fs::Metadata) -> Option<i64> {
    None
}

/// The identity of the file at `p`, symbolic links followed (None: nothing there).
pub fn path(p: &Path) -> Option<FileId> {
    std::fs::metadata(p).ok().map(|m| of(p, &m))
}

/// The identity of the file at `p` itself, a symbolic link not followed (None: nothing there).
pub fn path_nofollow(p: &Path) -> Option<FileId> {
    std::fs::symlink_metadata(p).ok().map(|m| of(p, &m))
}

/// Does the filesystem where `dir` is (an existing directory) tell a directory removed and made again at once from
/// the one that was there? macOS: always (no inode reuse). Linux: when it gives directories a generation.
pub fn tells_rebirth(dir: &Path) -> bool {
    if cfg!(target_os = "linux") {
        path(dir).is_some_and(|id| id.generation.is_some())
    } else {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_removed_and_made_again_is_another_and_one_that_lives_stays_itself() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("ws");
        std::fs::create_dir(&p).unwrap();
        let first = path(&p).unwrap();
        // Living: entries added and removed, its mode changed. Still the same.
        std::fs::write(p.join("f"), "x").unwrap();
        std::fs::remove_file(p.join("f")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(path(&p), Some(first));
        assert_eq!(path_nofollow(&p), Some(first));
        assert!(first.same(&FileId { generation: None, ..first }), "a signal not read is no difference");
        std::fs::remove_dir(&p).unwrap();
        assert_eq!(path(&p), None);
        if !tells_rebirth(d.path()) {
            eprintln!("skipped: this filesystem doesn't tell a directory made again from the one that was there");
            return;
        }
        // Made again at once, many times: never the same (Linux hands the freed inode straight back).
        let mut seen = vec![first];
        for _ in 0..50 {
            std::fs::create_dir(&p).unwrap();
            let now = path(&p).unwrap();
            assert!(!seen.iter().any(|s| s.same(&now)), "{now:?} again");
            seen.push(now);
            std::fs::remove_dir(&p).unwrap();
        }
    }

    #[test]
    fn a_file_rewritten_in_place_stays_itself() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        std::fs::write(&f, "a").unwrap();
        let first = path(&f).unwrap();
        std::fs::write(&f, "bb").unwrap();
        assert_eq!(path(&f), Some(first));
    }
}
