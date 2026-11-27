//! Per-bulb desired state, persisted as JSON and guarded by flock(2) locks.

use crate::cli::{PartKind, PartValue};
#[allow(deprecated)]
use nix::fcntl::flock;
use nix::fcntl::FlockArg;
use nix::time::{clock_gettime, ClockId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::PathBuf;

/// Milliseconds from CLOCK_MONOTONIC, comparable across processes.
pub fn mono_ms() -> u64 {
    let ts = clock_gettime(ClockId::CLOCK_MONOTONIC).expect("clock_gettime");
    ts.tv_sec() as u64 * 1000 + ts.tv_nsec() as u64 / 1_000_000
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartState {
    pub value: PartValue,
    pub seq: u64,
    pub ts_ms: u64,
    pub done_seq: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub seq: u64,
    pub parts: BTreeMap<PartKind, PartState>,
}

impl State {
    pub fn merge(&mut self, parts: &[PartValue], now_ms: u64) {
        self.seq += 1;
        for v in parts {
            let kind = v.kind();
            let done_seq = self.parts.get(&kind).map_or(0, |p| p.done_seq);
            self.parts.insert(
                kind,
                PartState { value: v.clone(), seq: self.seq, ts_ms: now_ms, done_seq },
            );
        }
    }

    pub fn pending(&self) -> Vec<PartKind> {
        self.parts
            .iter()
            .filter(|(_, p)| p.seq > p.done_seq)
            .map(|(k, _)| *k)
            .collect()
    }

    /// Marks pending parts older than `expiry_ms` done and returns them.
    ///
    /// A `ts_ms` after `now_ms` also expires: the state directory survives
    /// reboots and CLOCK_MONOTONIC restarts, so such a part is from an earlier
    /// boot and its age is unknown.
    pub fn expire(&mut self, now_ms: u64, expiry_ms: u64) -> Vec<(PartKind, PartValue)> {
        let mut out = Vec::new();
        for (k, p) in self.parts.iter_mut() {
            if p.seq > p.done_seq && (p.ts_ms > now_ms || now_ms - p.ts_ms >= expiry_ms) {
                p.done_seq = p.seq;
                out.push((*k, p.value.clone()));
            }
        }
        out
    }

    pub fn confirm(&mut self, kind: PartKind, seq: u64) -> bool {
        match self.parts.get_mut(&kind) {
            Some(p) if p.seq == seq => {
                p.done_seq = seq;
                true
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    pub dir: PathBuf,
    pub host: String,
}

fn lock_fd(file: &File, arg: FlockArg) -> io::Result<()> {
    #[allow(deprecated)]
    flock(file.as_raw_fd(), arg).map_err(io::Error::from)
}

impl Store {
    fn path(&self, suffix: &str) -> PathBuf {
        self.dir.join(format!("{}.{}", self.host, suffix))
    }

    fn open_lock(&self, suffix: &str) -> io::Result<File> {
        fs::create_dir_all(&self.dir)?;
        OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.path(suffix))
    }

    /// Blocking exclusive flock on `<host>.state.lock`.
    pub fn lock(&self) -> io::Result<Locked> {
        let file = self.open_lock("state.lock")?;
        lock_fd(&file, FlockArg::LockExclusive)?;
        Ok(Locked { _file: file, state_path: self.path("state") })
    }

    /// Non-blocking exclusive flock on `<host>.worker.lock`; `None` if held.
    pub fn try_worker_lock(&self) -> io::Result<Option<WorkerLock>> {
        let file = self.open_lock("worker.lock")?;
        match lock_fd(&file, FlockArg::LockExclusiveNonblock) {
            Ok(()) => Ok(Some(WorkerLock { file })),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Holds the state lock; `Drop` unlocks explicitly, then closes.
///
/// The explicit unlock matters when a forked child inherited a duplicate of the
/// fd: closing alone would leave the lock held until the child closes its copy.
pub struct Locked {
    _file: File,
    state_path: PathBuf,
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = lock_fd(&self._file, FlockArg::Unlock);
    }
}

impl Locked {
    /// Missing, empty or corrupt files read as the empty state.
    pub fn read(&self) -> State {
        self.read_checked().0
    }

    /// As `read`, plus whether the file existed but could not be used
    /// (unreadable, empty or not valid JSON). A missing file is not corrupt.
    pub fn read_checked(&self) -> (State, bool) {
        match fs::read(&self.state_path) {
            Ok(b) => match serde_json::from_slice(&b) {
                Ok(s) => (s, false),
                Err(_) => (State::default(), true),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => (State::default(), false),
            Err(_) => (State::default(), true),
        }
    }

    pub fn write(&self, s: &State) -> io::Result<()> {
        let mut tmp = self.state_path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let mut f = File::create(&tmp)?;
        // No fsync: the state is disposable and rename keeps it atomic for
        // concurrent readers; after a power loss it may read as corrupt (empty).
        f.write_all(&serde_json::to_vec(s).map_err(io::Error::other)?)?;
        fs::rename(&tmp, &self.state_path)
    }
}

/// Holds the worker lock. `Drop` only closes the fd and does not unlock, so a
/// forked child that inherited the open file description keeps the lock.
pub struct WorkerLock {
    file: File,
}

impl WorkerLock {
    pub fn raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    /// Explicitly unlock (affects every duplicate of the description), then close.
    pub fn release(self) {
        let _ = lock_fd(&self.file, FlockArg::Unlock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Ambient, Hs, Main, PartKind, PartValue};

    fn store(dir: &std::path::Path) -> Store {
        Store { dir: dir.to_path_buf(), host: "bulb".to_string() }
    }

    #[test]
    fn merge_sets_seq_once_per_call() {
        let mut s = State::default();
        s.merge(&[PartValue::Main(Main::On), PartValue::Ct(3000)], 10);
        assert_eq!(s.seq, 1);
        for p in s.parts.values() {
            assert_eq!(p.seq, 1);
            assert_eq!(p.done_seq, 0);
            assert_eq!(p.ts_ms, 10);
        }
        assert_eq!(s.parts.len(), 2);
    }

    #[test]
    fn newer_merge_supersedes() {
        let mut s = State::default();
        s.merge(&[PartValue::Main(Main::Off)], 1);
        s.merge(&[PartValue::Main(Main::On)], 2);
        assert_eq!(s.pending(), vec![PartKind::Main]);
        assert_eq!(s.parts[&PartKind::Main].value, PartValue::Main(Main::On));
        assert!(!s.confirm(PartKind::Main, 1));
        assert!(s.confirm(PartKind::Main, 2));
        assert!(s.pending().is_empty());
    }

    #[test]
    fn pending_in_part_order() {
        let mut s = State::default();
        s.merge(
            &[
                PartValue::AmbientHs(Hs { hue: 1, sat: 2 }),
                PartValue::Main(Main::On),
            ],
            1,
        );
        assert_eq!(s.pending(), vec![PartKind::Main, PartKind::AmbientHs]);
    }

    #[test]
    fn expire_drops_old() {
        let mut s = State::default();
        s.merge(&[PartValue::Main(Main::On)], 0);
        s.merge(&[PartValue::Ambient(Ambient::On)], 1);
        let exp = s.expire(60_000, 60_000);
        assert_eq!(exp, vec![(PartKind::Main, PartValue::Main(Main::On))]);
        assert_eq!(s.pending(), vec![PartKind::Ambient]);
    }

    #[test]
    fn expire_drops_future_timestamp() {
        // After a reboot CLOCK_MONOTONIC restarts, so a surviving part looks
        // like it comes from the future; it must expire, not live forever.
        let mut s = State::default();
        s.merge(&[PartValue::Main(Main::On)], 10_000_000 + 5);
        let exp = s.expire(5, 60_000);
        assert_eq!(exp, vec![(PartKind::Main, PartValue::Main(Main::On))]);
        assert!(s.pending().is_empty());
    }

    #[test]
    fn expire_keeps_same_ms_part() {
        let mut s = State::default();
        s.merge(&[PartValue::Main(Main::On)], 7);
        assert!(s.expire(7, 60_000).is_empty());
        assert_eq!(s.pending(), vec![PartKind::Main]);
    }

    #[test]
    fn corrupt_file_reads_empty() {
        let d = tempfile::tempdir().unwrap();
        let st = store(d.path());
        std::fs::write(d.path().join("bulb.state"), "{garbage").unwrap();
        let l = st.lock().unwrap();
        assert_eq!(l.read(), State::default());
        std::fs::write(d.path().join("bulb.state"), "").unwrap();
        assert_eq!(l.read(), State::default());
    }

    #[test]
    fn read_checked_flags_corruption() {
        let d = tempfile::tempdir().unwrap();
        let st = store(d.path());
        let l = st.lock().unwrap();
        assert_eq!(l.read_checked(), (State::default(), false), "missing is not corrupt");
        let mut s = State::default();
        s.merge(&[PartValue::Main(Main::On)], 1);
        l.write(&s).unwrap();
        assert_eq!(l.read_checked(), (s, false));
        std::fs::write(d.path().join("bulb.state"), "{garbage").unwrap();
        assert_eq!(l.read_checked(), (State::default(), true));
        // Writes are whole-file renames, so an empty file is damage too.
        std::fs::write(d.path().join("bulb.state"), "").unwrap();
        assert_eq!(l.read_checked(), (State::default(), true));
    }

    #[test]
    fn worker_lock_is_exclusive() {
        let d = tempfile::tempdir().unwrap();
        let st = store(d.path());
        let first = st.try_worker_lock().unwrap().unwrap();
        assert!(st.try_worker_lock().unwrap().is_none());
        first.release();
        assert!(st.try_worker_lock().unwrap().is_some());
    }

    #[test]
    fn merge_keeps_done_seq() {
        let mut s = State::default();
        s.merge(&[PartValue::Main(Main::On)], 1);
        assert!(s.confirm(PartKind::Main, 1));
        s.merge(&[PartValue::Main(Main::Off)], 2);
        let p = &s.parts[&PartKind::Main];
        assert_eq!((p.seq, p.done_seq), (2, 1));
        assert_eq!(s.pending(), vec![PartKind::Main]);
    }

    #[test]
    fn worker_lock_drop_does_not_unlock_shared_description() {
        let d = tempfile::tempdir().unwrap();
        let st = store(d.path());
        let lock = st.try_worker_lock().unwrap().unwrap();
        let dup = lock.file.try_clone().unwrap();
        drop(lock);
        assert!(st.try_worker_lock().unwrap().is_none());
        drop(dup);
        assert!(st.try_worker_lock().unwrap().is_some());
    }

    #[test]
    fn locked_drop_unlocks_despite_inherited_copy() {
        let d = tempfile::tempdir().unwrap();
        let st = store(d.path());
        let l = st.lock().unwrap();
        // What a forked child holds until it closes its stray fds.
        let dup = l._file.try_clone().unwrap();
        drop(l);
        let other = st.open_lock("state.lock").unwrap();
        lock_fd(&other, FlockArg::LockExclusiveNonblock).expect("state.lock still held");
        drop(dup);
    }

    #[test]
    fn write_read_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let st = store(&d.path().join("sub"));
        let mut s = State::default();
        s.merge(&[PartValue::Main(Main::Normal(50)), PartValue::Ct(2700)], 5);
        let l = st.lock().unwrap();
        assert_eq!(l.read(), State::default());
        l.write(&s).unwrap();
        assert_eq!(l.read(), s);
    }

    #[test]
    fn mono_ms_advances() {
        let a = mono_ms();
        assert!(a > 0);
        assert!(mono_ms() >= a);
    }
}
