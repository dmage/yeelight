//! Detaching the worker from the client, so Home Assistant only waits for the client.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use nix::unistd::{close, dup2, fork, setsid, ForkResult};

/// Threads in this process, or `None` if `/proc` is unavailable.
fn thread_count() -> Option<usize> {
    fs::read_dir("/proc/self/task").ok().map(|d| d.count())
}

/// Open fds of this process, collected before any is closed.
fn open_fds() -> Vec<RawFd> {
    match fs::read_dir("/proc/self/fd") {
        Ok(dir) => dir
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .collect(),
        Err(_) => (3..1024).collect(),
    }
}

/// In the child: new session, fds 0-2 redirected, every other fd but `keep` closed.
fn detach(keep: RawFd, log: &Path) {
    let _ = setsid();
    if let Ok(null) = File::open("/dev/null") {
        let _ = dup2(null.as_raw_fd(), 0);
    }
    let out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .or_else(|_| OpenOptions::new().write(true).open("/dev/null"));
    if let Ok(out) = out {
        let _ = dup2(out.as_raw_fd(), 1);
        let _ = dup2(out.as_raw_fd(), 2);
    }
    // `null` and `out` are closed by now; this closes the inherited pipes
    // (Home Assistant waits for EOF on them), the state.lock copy and the rest.
    for fd in open_fds() {
        if fd > 2 && fd != keep {
            let _ = close(fd);
        }
    }
}

/// Forks a detached child that runs `f` and then `_exit(0)`s; the parent
/// returns `Ok` at once without waiting.
///
/// The child calls `setsid`, points fd 0 at `/dev/null` and fds 1 and 2 at
/// `log` (append), and closes every fd above 2 except `keep`, so it inherits
/// `keep` (the worker lock) and nothing a caller could be waiting on.
///
/// Refuses to fork when the process has more than one thread.
pub fn spawn_detached(keep: RawFd, log: &Path, f: impl FnOnce()) -> io::Result<()> {
    if let Some(n) = thread_count().filter(|n| *n > 1) {
        return Err(io::Error::other(format!("refusing to fork with {n} threads")));
    }
    // SAFETY: the process is single-threaded (checked above), so the child may
    // allocate and do I/O freely. It never returns into the caller.
    match unsafe { fork() }.map_err(io::Error::from)? {
        ForkResult::Parent { .. } => Ok(()),
        ForkResult::Child => {
            detach(keep, log);
            let code = match panic::catch_unwind(AssertUnwindSafe(f)) {
                Ok(()) => 0,
                Err(_) => 1,
            };
            // SAFETY: _exit ends the child without running the parent's
            // destructors or atexit handlers.
            unsafe { libc::_exit(code) }
        }
    }
}
