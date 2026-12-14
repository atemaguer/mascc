//! The board's long-lived processes keep only their stdin, stdout and stderr: `mascc task run`'s child, and
//! `mascc board serve`.
//!
//! On macOS, Rust's std makes a pipe or socket and only then sets close-on-exec on it (there is no `pipe2`): a child
//! started on another thread in between inherits that descriptor, and as long as the child runs (here: as long as the
//! task) a reader of that pipe never sees EOF. In the child, between fork and exec, [`stdio_only`] marks every
//! descriptor above stderr close-on-exec. Linux needs nothing: std creates every descriptor with O_CLOEXEC there.
//! [`drop_inherited`] is the same from the other side: `mascc board serve`, which runs until stopped, closes as it
//! starts whatever its parent leaked into it. The board's own copy of stig's rule (mascc-stig-git `child`): the two
//! tools share no code but the shared crates.

use std::process::Command;

/// Start the child with only its stdin, stdout and stderr (set those to null, a file or a pipe of its own).
pub(crate) fn stdio_only(cmd: &mut Command) -> &mut Command {
    #[cfg(target_vendor = "apple")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: the closure makes system calls only, on its own stack: no allocation, no lock (async-signal-safe).
        unsafe {
            cmd.pre_exec(|| {
                cloexec_above_stderr();
                Ok(())
            });
        }
    }
    cmd
}

/// Close every descriptor above stderr that this process was started with. Call it first thing, before the process
/// opens anything itself.
pub(crate) fn drop_inherited() {
    #[cfg(target_vendor = "apple")]
    let fds: Vec<i32> = {
        let mut buf = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; 4096];
        match list_fds(&mut buf) {
            Some(n) => buf[..n].iter().map(|f| f.proc_fd).collect(),
            None => (3..max_fd()).collect(),
        }
    };
    #[cfg(not(target_vendor = "apple"))]
    let fds: Vec<i32> = match std::fs::read_dir("/proc/self/fd") {
        // read_dir's own descriptor is in the list, closed by the time it is used.
        Ok(dir) => dir.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect(),
        Err(_) => vec![],
    };
    for fd in fds.into_iter().filter(|fd| *fd > 2) {
        // SAFETY: nothing in this process uses a descriptor it inherited.
        unsafe { libc::close(fd) };
    }
}

/// The open descriptors into `buf`; None when they may not all fit (or the call failed). A system call only: safe
/// between fork and exec.
#[cfg(target_vendor = "apple")]
fn list_fds(buf: &mut [libc::proc_fdinfo]) -> Option<usize> {
    let size = std::mem::size_of::<libc::proc_fdinfo>();
    let cap = std::mem::size_of_val(buf) as libc::c_int;
    // SAFETY: the buffer is `cap` bytes.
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
