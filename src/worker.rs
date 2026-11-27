//! The per-bulb worker: drives the bulb to the latest desired state, then exits.
//!
//! Only the holder of `worker.lock` runs this. The state lock is only ever
//! held briefly, never across network I/O or sleeps.

use std::io;
use std::thread;
use std::time::{Duration, Instant};

use crate::cli::{Ambient, Main, PartKind, PartValue, Timings};
use crate::conn::{connect, CmdError, Conn};
use crate::log::Log;
use crate::plan::{commands, satisfied, Cmd, Record};
use crate::state::{mono_ms, State, Store, WorkerLock};

/// Why `commands` dropped a part.
fn drop_reason(kind: PartKind) -> &'static str {
    match kind {
        PartKind::Ct => "main is off or moonlight",
        PartKind::AmbientHs => "ambient is off",
        _ => "not applicable",
    }
}

fn describe(v: &PartValue) -> String {
    match v {
        PartValue::Main(Main::Off) => "main=off".into(),
        PartValue::Main(Main::On) => "main=on".into(),
        PartValue::Main(Main::Moonlight(b)) => format!("main=moonlight:{b}"),
        PartValue::Main(Main::Normal(b)) => format!("main=normal:{b}"),
        PartValue::Ct(k) => format!("ct={k}"),
        PartValue::Ambient(Ambient::Off) => "ambient=off".into(),
        PartValue::Ambient(Ambient::On) => "ambient=on".into(),
        PartValue::Ambient(Ambient::Bright(b)) => format!("ambient={b}"),
        PartValue::AmbientHs(h) => format!("ambient_hs={},{}", h.hue, h.sat),
    }
}

fn describe_cmd(c: &Cmd) -> String {
    let params: Vec<String> = c.params.iter().map(|p| p.to_string()).collect();
    format!("{} {}", c.method, params.join(" "))
}

/// The first pending part, as picked by a snapshot.
struct Job {
    kind: PartKind,
    seq: u64,
    value: PartValue,
    cmds: Vec<Cmd>,
    /// `ts_ms` of the oldest pending part: connecting gives up when it expires.
    oldest_ts_ms: u64,
}

struct Worker<'a> {
    store: &'a Store,
    port: u16,
    t: &'a Timings,
    log: &'a mut Log,
    conn: Option<Conn>,
    rec: Record,
    /// The connection completed a command or survived a linger slice. Only then
    /// is an EOF found before a command benign; on a fresh connection it is a
    /// failure, so a bulb that closes every connection gets backoff, not a loop.
    proven: bool,
    backoff_idx: usize,
    last_error: Option<String>,
    /// Linger lasts `t.linger` from here; reset by every confirmation.
    linger_from: Instant,
}

impl Worker<'_> {
    fn host(&self) -> &str {
        &self.store.host
    }

    fn info(&mut self, msg: &str) {
        let host = self.store.host.clone();
        self.log.info(&host, msg);
    }

    fn warn(&mut self, msg: &str) {
        let host = self.store.host.clone();
        self.log.warn(&host, msg);
    }

    fn expiry_ms(&self) -> u64 {
        self.t.expiry.as_millis() as u64
    }

    /// Reads the state under a brief state lock.
    fn read(&self) -> io::Result<State> {
        Ok(self.store.lock()?.read())
    }

    /// Step 2. Under the state lock: expire old parts, mark dependency drops
    /// done, and pick the first pending part in part order.
    fn snapshot(&mut self) -> io::Result<Option<Job>> {
        let l = self.store.lock()?;
        let (mut s, corrupt) = l.read_checked();
        let mut dirty = false;
        let mut notes: Vec<(bool, String)> = Vec::new();
        if corrupt {
            // Only here, not in the polling reads, so it is logged once per pass.
            notes.push((true, "state file corrupt, starting from empty state".into()));
            dirty = true;
        }

        let expired = s.expire(mono_ms(), self.expiry_ms());
        for (_, v) in &expired {
            let why = self.last_error.as_deref().unwrap_or("none");
            notes.push((true, format!("expired {}; last error: {why}", describe(v))));
            dirty = true;
        }

        let mut job = None;
        for kind in s.pending() {
            let p = &s.parts[&kind];
            let (seq, value) = (p.seq, p.value.clone());
            match commands(kind, &s) {
                None => {
                    s.confirm(kind, seq);
                    dirty = true;
                    self.linger_from = Instant::now();
                    notes.push((false, format!("dropped {}: {}", describe(&value), drop_reason(kind))));
                }
                Some(cmds) => {
                    let oldest_ts_ms = s
                        .parts
                        .values()
                        .filter(|p| p.seq > p.done_seq)
                        .map(|p| p.ts_ms)
                        .min()
                        .unwrap_or(p.ts_ms);
                    job = Some(Job { kind, seq, value, cmds, oldest_ts_ms });
                    break;
                }
            }
        }
        if dirty {
            l.write(&s)?;
        }
        drop(l);
        for (warn, msg) in notes {
            if warn {
                self.warn(&msg);
            } else {
                self.info(&msg);
            }
        }
        Ok(job)
    }

    /// Step 1. Connect, retrying until the oldest pending part expires.
    fn connect(&mut self, job: &Job) -> bool {
        // +1 ms so the following snapshot sees the part as expired. The
        // snapshot already expired future timestamps; the cap keeps the
        // deadline within one expiry period regardless.
        let left = (job.oldest_ts_ms + self.expiry_ms() + 1)
            .saturating_sub(mono_ms())
            .min(self.expiry_ms() + 1);
        let give_up_at = Instant::now() + Duration::from_millis(left);
        match connect(self.host(), self.port, self.t.connect_attempt, give_up_at) {
            Ok(c) => {
                self.conn = Some(c);
                self.proven = false;
                self.rec.clear();
                true
            }
            Err(e) => {
                let msg = format!("connect failed: {e}");
                self.warn(&msg);
                self.last_error = Some(msg);
                false
            }
        }
    }

    /// Steps 3 and 4. `Ok(())` also covers "superseded or failed, go to 2".
    fn apply(&mut self, job: &Job) -> io::Result<()> {
        for cmd in &job.cmds {
            // Re-snapshot before every command; abandon the part if superseded,
            // or if another part changed what it needs (e.g. main became off
            // under a ct job): step 2 then drops or re-plans it.
            let s = self.read()?;
            if s.parts.get(&job.kind).map(|p| p.seq) != Some(job.seq) {
                self.info(&format!("{} superseded", describe(&job.value)));
                return Ok(());
            }
            if commands(job.kind, &s).as_ref() != Some(&job.cmds) {
                return Ok(());
            }
            let Some(conn) = self.conn.as_mut() else {
                return Ok(()); // not connected: back to step 2, which connects
            };
            // Take in pushes already on the socket so the record is current.
            // A proven connection that closed while idle is not a failure: as in
            // linger, drop it and go back to step 2, which reconnects without backoff.
            if let Err(e) = conn.drain(&mut self.rec) {
                if !self.proven {
                    self.failure(&format!("connection closed before any command: {e}"), s.seq)?;
                    return Ok(());
                }
                self.conn = None;
                self.rec.clear();
                self.info(&format!("connection closed: {e}"));
                return Ok(());
            }
            if satisfied(cmd, &self.rec) {
                continue;
            }
            match conn.send(cmd, &mut self.rec, self.t.reply) {
                Ok(()) => {
                    self.proven = true;
                    self.backoff_idx = 0;
                    self.last_error = None;
                }
                Err(e) => {
                    let what = match e {
                        CmdError::Bulb(m) => format!("error reply {m:?}"),
                        e => e.to_string(),
                    };
                    self.failure(&format!("{} failed: {what}", describe_cmd(cmd)), s.seq)?;
                    return Ok(());
                }
            }
        }

        // Step 4. Confirm only if the part was not superseded meanwhile.
        let l = self.store.lock()?;
        let mut s = l.read();
        let confirmed = s.confirm(job.kind, job.seq);
        if confirmed {
            l.write(&s)?;
        }
        drop(l);
        if confirmed {
            self.linger_from = Instant::now();
            self.info(&format!("applied {}", describe(&job.value)));
        } else {
            self.info(&format!("{} superseded", describe(&job.value)));
        }
        Ok(())
    }

    /// Step 5. Drop the connection, then back off, cut short when `State.seq`
    /// moves past `seen_seq` (the seq of the snapshot before the failed command).
    fn failure(&mut self, msg: &str, seen_seq: u64) -> io::Result<()> {
        self.warn(msg);
        self.last_error = Some(msg.to_string());
        self.conn = None;
        self.rec.clear();

        let b = &self.t.backoff;
        let delay = b.get(self.backoff_idx).or(b.last()).copied().unwrap_or_default();
        self.backoff_idx = (self.backoff_idx + 1).min(b.len().saturating_sub(1));
        let end = Instant::now() + delay;
        loop {
            let now = Instant::now();
            if now >= end {
                return Ok(());
            }
            thread::sleep(self.t.poll.min(end - now));
            if self.read()?.seq != seen_seq {
                return Ok(());
            }
        }
    }

    /// Step 6. `Ok(true)` when something became pending.
    fn linger(&mut self) -> io::Result<bool> {
        let deadline = self.linger_from + self.t.linger;
        loop {
            if !self.read()?.pending().is_empty() {
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let slice = self.t.poll.min(deadline - now);
            match self.conn.as_mut() {
                Some(c) => {
                    match c.pump(&mut self.rec, slice) {
                        Ok(()) => self.proven = true,
                        Err(e) => {
                            self.conn = None;
                            self.rec.clear();
                            self.info(&format!("connection closed: {e}"));
                        }
                    }
                }
                None => thread::sleep(slice),
            }
        }
    }

    /// Steps 2-6 until there is nothing left to do, then step 7.
    fn run(&mut self, lock: &mut Option<WorkerLock>) -> io::Result<()> {
        loop {
            match self.snapshot()? {
                Some(job) => {
                    if self.conn.is_none() && !self.connect(&job) {
                        continue;
                    }
                    self.apply(&job)?;
                }
                None => {
                    if self.linger()? {
                        continue;
                    }
                    // Step 7. Release worker.lock while holding state.lock.
                    let l = self.store.lock()?;
                    if !l.read().pending().is_empty() {
                        drop(l);
                        continue;
                    }
                    // Close the bulb connection first, so a successor worker
                    // never overlaps connections with this one.
                    self.conn = None;
                    if let Some(lock) = lock.take() {
                        lock.release();
                    }
                    drop(l);
                    return Ok(());
                }
            }
        }
    }
}

/// Runs the worker loop for `store.host` until nothing is pending after a
/// linger, then releases `lock` under the state lock and returns.
///
/// On a state-store I/O error it logs, releases `lock` and returns, which is
/// the same as a crash: pending parts stay, and the next client starts a worker.
pub fn run(store: &Store, lock: WorkerLock, port: u16, t: &Timings, log: &mut Log) {
    let mut w = Worker {
        store,
        port,
        t,
        log,
        conn: None,
        rec: Record::default(),
        proven: false,
        backoff_idx: 0,
        last_error: None,
        linger_from: Instant::now(),
    };
    let mut lock = Some(lock);
    if let Err(e) = w.run(&mut lock) {
        w.warn(&format!("state store error, worker exiting: {e}"));
    }
    let Some(lock) = lock else { return }; // step 7 already released it
    // As in step 7, release worker.lock under state.lock (best effort: if the
    // state lock cannot be taken either, release anyway), and close the
    // connection first.
    let l = store.lock();
    match &l {
        Ok(l) => {
            let s = l.read();
            let pending: Vec<String> =
                s.pending().iter().map(|k| describe(&s.parts[k].value)).collect();
            if !pending.is_empty() {
                w.warn(&format!("leaving pending: {}", pending.join(" ")));
            }
        }
        Err(e) => w.warn(&format!("cannot lock state, releasing worker lock anyway: {e}")),
    }
    w.conn = None;
    lock.release();
    drop(l);
}
