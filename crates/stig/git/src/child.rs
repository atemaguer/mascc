//! Children that keep only the file descriptors they were given.
//!
//! On macOS, Rust's std makes a pipe or socket with `pipe()`/`socket()`/`accept()` and only then sets close-on-exec
//! on it: there is no `pipe2`. A child started on another thread in between inherits that descriptor, since
//! `posix_spawn` and `exec` keep every descriptor that isn't close-on-exec. When that child lives long (a
//! `git cat-file --batch`, a background `mascc daemon`), it holds the other thread's pipe open, and a reader of that
//! pipe never sees EOF: `Command::output()` of a short git command hangs for as long as the long-lived child runs.
//! That hung a test for 18 minutes, with no CPU used.
//!
//! [`stdio_only`] closes the window for the children that matter: in the child, between fork and exec, it marks every
//! descriptor above stderr close-on-exec, so the program starts with its stdin, stdout and stderr and nothing else.
//! Linux needs nothing: std creates every descriptor with O_CLOEXEC there, atomically.
//!
//! [`drop_inherited`] is the same thing from the other side: a long-lived mascc process (`mascc serve`, the daemon,
//! a gateway) closes, as it starts, whatever its parent leaked into it, so a parent without this care (a test harness,
//! another language's SDK) can't have its pipe held open by mascc.

use std::process::Command;

/// Start the child with only its stdin, stdout and stderr (set those to null, a file or a pipe of its own: none of
/// them should be the caller's). For long-lived children; a short one only delays another reader's EOF until it exits.
pub fn stdio_only(cmd: &mut Command) -> &mut Command {
    #[cfg(target_vendor = "apple")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: the closure makes system calls only, on its own stack: no allocation, no lock (async-signal-safe).
        unsafe {
            cmd.pre_exec(|| {
                cloexec_inherited();
                Ok(())
            });
        }
    }
    cmd
}

/// What [`stdio_only`] runs in the child, between fork and exec, for a Command of another kind (tokio's `pre_exec`):
/// every descriptor above stderr close-on-exec. Async-signal-safe. Nothing to do off macOS.
pub fn cloexec_inherited() {
    #[cfg(target_vendor = "apple")]
    cloexec_above_stderr();
}

/// Close every descriptor above stderr that this process was started with. Call it first thing, before the process
/// opens anything itself, and only in a process that is given nothing but its stdio (no socket activation).
pub fn drop_inherited() {
    for fd in open_fds() {
        if fd > 2 {
            // SAFETY: nothing in this process uses a descriptor it inherited.
            unsafe { libc::close(fd) };
        }
    }
}

/// The open descriptors (macOS: from the kernel; Linux: /proc/self/fd).
fn open_fds() -> Vec<i32> {
    #[cfg(target_vendor = "apple")]
    {
        let mut buf = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; 4096];
        if let Some(n) = list_fds(&mut buf) {
            return buf[..n].iter().map(|f| f.proc_fd).collect();
        }
        (3..max_fd()).collect()
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        let Ok(dir) = std::fs::read_dir("/proc/self/fd") else { return vec![] };
        // read_dir's own descriptor is in the list, closed by the time it is used.
        dir.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
    }
}

/// The open descriptors into `buf`; None when they may not all fit (or the call failed).
#[cfg(target_vendor = "apple")]
fn list_fds(buf: &mut [libc::proc_fdinfo]) -> Option<usize> {
    let size = std::mem::size_of::<libc::proc_fdinfo>();
    let cap = std::mem::size_of_val(buf) as libc::c_int;
    // SAFETY: the buffer is `cap` bytes; proc_pidinfo is a system call, safe between fork and exec.
    let got = unsafe { libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, buf.as_mut_ptr().cast(), cap) };
    (got > 0 && got < cap).then(|| got as usize / size)
}

#[cfg(target_vendor = "apple")]
fn max_fd() -> i32 {
    // SAFETY: getdtablesize has no preconditions.
    unsafe { libc::getdtablesize() }.max(3)
}

/// Between fork and exec: every descriptor above stderr close-on-exec.
#[cfg(target_vendor = "apple")]
fn cloexec_above_stderr() {
    let set = |fd: i32| {
        // SAFETY: F_SETFD on a number that may not be open only fails with EBADF.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    };
    // On the stack: no allocation after fork. More descriptors than this: every number up to the limit.
    let mut buf = [libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; 1024];
    match list_fds(&mut buf) {
        Some(n) => buf[..n].iter().filter(|f| f.proc_fd > 2).for_each(|f| set(f.proc_fd)),
        None => (3..max_fd()).for_each(set),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::process::Stdio;

    /// A descriptor without close-on-exec, as a pipe is on macOS for a moment, doesn't reach a stdio_only child.
    #[test]
    fn a_leaked_descriptor_doesnt_reach_the_child() {
        let f = std::fs::File::open("/dev/null").unwrap();
        let fd = f.as_raw_fd();
        // SAFETY: clearing close-on-exec on our own open descriptor.
        unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
        let probe = format!("if [ -e /dev/fd/{fd} ]; then echo open; else echo closed; fi");
        let run = |stdio: bool| {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", &probe]).stdin(Stdio::null()).stderr(Stdio::null());
            if stdio {
                stdio_only(&mut c);
            }
            String::from_utf8(c.output().unwrap().stdout).unwrap().trim().to_string()
        };
        assert_eq!(run(false), "open", "the descriptor is inherited without stdio_only");
        #[cfg(target_vendor = "apple")]
        assert_eq!(run(true), "closed");
        drop(f);
    }
}
