//! A long-lived child must not hold another thread's pipe open (mascc_stig_git::child).
//!
//! On macOS std makes a pipe with pipe() and then sets close-on-exec on it; a child started on another thread in that
//! moment inherits the pipe. When the child lives long, a reader of the pipe never sees EOF: `Command::output()` hangs.
//! Here one thread starts long-lived children while others read short-lived children's output to EOF; a read that
//! takes seconds is the hang (it lasts until the long-lived children are killed, at the end).

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const READERS: usize = 6;
const RUN: Duration = Duration::from_secs(3);
/// A short child's output read slower than this is held open by someone else.
const STUCK: Duration = Duration::from_secs(2);
const MAX_LONG: usize = 300;

/// One test at a time: the unfixed race's children would hold the others' pipes.
fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether some short child's output was held open past STUCK.
fn race(stdio_only: bool) -> bool {
    let _one = one_at_a_time();
    let stop = Arc::new(AtomicBool::new(false));
    let t0 = Instant::now();
    let ms = move || t0.elapsed().as_millis() as u64;
    let long: Arc<Mutex<Vec<Child>>> = Arc::default();
    let spawner = {
        let (stop, long) = (stop.clone(), long.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) && long.lock().unwrap().len() < MAX_LONG {
                let mut c = Command::new("/bin/sleep");
                c.arg("600").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
                if stdio_only {
                    mascc_stig_git::child::stdio_only(&mut c);
                }
                if let Ok(ch) = c.spawn() {
                    long.lock().unwrap().push(ch);
                }
            }
        })
    };
    // Each reader's last progress: when its current read started, or u64::MAX between reads.
    let started: Arc<Vec<AtomicU64>> = Arc::new((0..READERS).map(|_| AtomicU64::new(u64::MAX)).collect());
    let readers: Vec<_> = (0..READERS)
        .map(|i| {
            let (stop, started) = (stop.clone(), started.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    started[i].store(ms(), Ordering::Relaxed);
                    let out = Command::new("/bin/echo").arg("x").stdin(Stdio::null()).output().expect("echo runs");
                    started[i].store(u64::MAX, Ordering::Relaxed);
                    assert_eq!(out.stdout, b"x\n");
                }
            })
        })
        .collect();
    let mut stuck = false;
    while t0.elapsed() < RUN && !stuck {
        std::thread::sleep(Duration::from_millis(50));
        let now = ms();
        stuck = started.iter().any(|s| {
            let s = s.load(Ordering::Relaxed);
            s != u64::MAX && now.saturating_sub(s) > STUCK.as_millis() as u64
        });
    }
    stop.store(true, Ordering::Relaxed);
    spawner.join().unwrap();
    // Killing the long-lived children closes what they hold: a stuck reader finishes.
    for mut c in long.lock().unwrap().drain(..) {
        let _ = c.kill();
        let _ = c.wait();
    }
    for r in readers {
        r.join().unwrap();
    }
    stuck
}

#[test]
fn a_long_lived_child_doesnt_hold_another_threads_pipe() {
    // A few rounds: the window is short, and a round that misses it proves nothing.
    for round in 0..2 {
        assert!(!race(true), "round {round}: a short child's output was held open by a long-lived stdio_only child");
    }
}

/// The race itself, without stdio_only: macOS only, and by chance (ignored; run it to see the hang reproduced).
#[test]
#[ignore]
fn without_stdio_only_a_long_lived_child_holds_the_pipe() {
    assert!((0..5).any(|_| race(false)), "no read was held open in 5 rounds");
}

/// A long-lived mascc process closes, as it starts, a descriptor its parent leaked into it: here this test binary run
/// again, given a pipe's write end without close-on-exec. The pipe's reader sees EOF while that process still runs.
#[test]
fn drop_inherited_releases_a_leaked_pipe() {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    if let Some(fd) = std::env::var("MASCC_TEST_LEAKED_FD").ok().and_then(|v| v.parse::<i32>().ok()) {
        // The child: the descriptor is open until drop_inherited, then it runs on with it closed.
        assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0, "the leaked descriptor reached the child");
        mascc_stig_git::child::drop_inherited();
        assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0, "drop_inherited left it open");
        std::thread::sleep(Duration::from_secs(30));
        return;
    }
    let _one = one_at_a_time();
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    unsafe { libc::fcntl(r.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) }; // only the write end leaks
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "drop_inherited_releases_a_leaked_pipe", "--nocapture", "--test-threads=1"])
        .env("MASCC_TEST_LEAKED_FD", w.as_raw_fd().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    drop(w);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut r = std::fs::File::from(r);
        let _ = r.read_to_end(&mut Vec::new());
        let _ = tx.send(());
    });
    let eof = rx.recv_timeout(Duration::from_secs(10)).is_ok();
    let still_running = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let _ = child.wait();
    assert!(eof, "the pipe's reader got no EOF: the child still holds the write end");
    assert!(still_running, "the child exited (a failed assertion?) instead of running on");
}
