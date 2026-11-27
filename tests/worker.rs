mod common;

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use common::FakeBulb;
use serde_json::{json, Value};
use yeelight::cli::{Ambient, Main, PartKind, PartValue, Timings};
use yeelight::log::Log;
use yeelight::state::{mono_ms, Store, WorkerLock};
use yeelight::worker::run;

struct Env {
    _dir: tempfile::TempDir,
    store: Store,
    t: Timings,
    log_path: PathBuf,
}

fn env(linger_ms: u64, expiry_ms: u64) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let store = Store { dir: dir.path().join("state"), host: "127.0.0.1".to_string() };
    let t = Timings {
        linger: Duration::from_millis(linger_ms),
        expiry: Duration::from_millis(expiry_ms),
        ..Timings::default()
    };
    let log_path = dir.path().join("yeelight.log");
    Env { _dir: dir, store, t, log_path }
}

/// The client protocol: merge and test the worker lock, all under one state lock.
fn client(store: &Store, parts: &[PartValue]) -> Option<WorkerLock> {
    let l = store.lock().unwrap();
    let mut s = l.read();
    s.merge(parts, mono_ms());
    l.write(&s).unwrap();
    store.try_worker_lock().unwrap()
}

fn pending(store: &Store) -> Vec<PartKind> {
    store.lock().unwrap().read().pending()
}

fn spawn(e: &Env, lock: WorkerLock, port: u16) -> JoinHandle<()> {
    let store = e.store.clone();
    let t = e.t.clone();
    let path = e.log_path.clone();
    thread::spawn(move || {
        let mut log = Log::open(&path);
        run(&store, lock, port, &t, &mut log);
    })
}

/// Joins the worker, failing (not hanging) if it does not exit in time.
fn join(h: JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !h.is_finished() {
        assert!(Instant::now() < deadline, "worker did not exit within {timeout:?}");
        thread::sleep(Duration::from_millis(2));
    }
    h.join().expect("worker panicked");
}

fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

fn entry(method: &str, params: Value) -> (String, Vec<Value>) {
    (method.to_string(), params.as_array().unwrap().clone())
}

fn count(fake: &FakeBulb, method: &str) -> usize {
    fake.log().iter().filter(|(m, _)| m == method).count()
}

fn log_text(e: &Env) -> String {
    std::fs::read_to_string(&e.log_path).unwrap_or_default()
}

const JOIN: Duration = Duration::from_secs(5);

#[test]
fn applies_and_exits() {
    let fake = FakeBulb::start();
    let e = env(100, 1000);
    let lock = client(&e.store, &[PartValue::Main(Main::Normal(10))]).expect("worker lock");
    join(spawn(&e, lock, fake.port()), JOIN);
    assert_eq!(
        fake.log(),
        vec![
            entry("set_power", json!(["on", "smooth", 500, 1])),
            entry("set_bright", json!([10, "smooth", 500])),
        ]
    );
    assert!(pending(&e.store).is_empty());
    assert!(e.store.try_worker_lock().unwrap().is_some());
}

#[test]
fn skips_known_within_session() {
    let fake = FakeBulb::start();
    let e = env(500, 1000);
    let lock = client(&e.store, &[PartValue::Main(Main::Normal(10))]).unwrap();
    let h = spawn(&e, lock, fake.port());
    assert!(wait_until(JOIN, || fake.log().len() == 2 && pending(&e.store).is_empty()));
    assert!(client(&e.store, &[PartValue::Main(Main::Normal(10))]).is_none(), "worker gone");
    join(h, JOIN);
    assert_eq!(fake.log().len(), 2, "{:?}", fake.log());
    assert!(pending(&e.store).is_empty());
}

#[test]
fn newest_wins_mid_part() {
    let fake = FakeBulb::start();
    fake.set_delay(Duration::from_millis(200));
    let e = env(100, 1000);
    let lock = client(&e.store, &[PartValue::Main(Main::Moonlight(50))]).unwrap();
    let h = spawn(&e, lock, fake.port());
    assert!(wait_until(JOIN, || count(&fake, "set_power") >= 1));
    assert!(client(&e.store, &[PartValue::Main(Main::Off)]).is_none(), "worker gone");
    join(h, JOIN);
    assert_eq!(fake.props()["power"], json!("off"));
    assert_eq!(count(&fake, "set_bright"), 0, "{:?}", fake.log());
    assert!(pending(&e.store).is_empty());
}

#[test]
fn backoff_interrupted_by_new_request() {
    let fake = FakeBulb::start();
    fake.fail_next(100);
    // A 3 s backoff, so a worker that sleeps it out misses the 200 ms bound by seconds.
    let mut e = env(100, 10_000);
    e.t.backoff = vec![Duration::from_secs(3)];
    let lock = client(&e.store, &[PartValue::Main(Main::On)]).unwrap();
    let h = spawn(&e, lock, fake.port());
    thread::sleep(Duration::from_millis(300));
    fake.fail_next(0);
    let off = entry("set_power", json!(["off", "smooth", 500]));
    let t0 = Instant::now();
    assert!(client(&e.store, &[PartValue::Main(Main::Off)]).is_none(), "worker gone");
    assert!(
        wait_until(Duration::from_millis(200), || fake.log().contains(&off)),
        "set_power off not sent within 200 ms: {:?}",
        fake.log()
    );
    let took = t0.elapsed();
    join(h, JOIN);
    assert!(took < Duration::from_millis(200), "{took:?}");
    assert_eq!(fake.props()["power"], json!("off"));
    assert!(pending(&e.store).is_empty());
    assert!(log_text(&e).contains(" WARN "), "{}", log_text(&e));
}

#[test]
fn record_cleared_on_drop() {
    let fake = FakeBulb::start();
    let e = env(500, 1000);
    let lock = client(&e.store, &[PartValue::Ambient(Ambient::Off)]).unwrap();
    let h = spawn(&e, lock, fake.port());
    assert!(wait_until(JOIN, || count(&fake, "bg_set_power") == 1
        && pending(&e.store).is_empty()));
    fake.drop_all();
    assert!(fake.wait_connections(0, JOIN));
    assert!(client(&e.store, &[PartValue::Ambient(Ambient::Off)]).is_none(), "worker gone");
    join(h, JOIN);
    assert_eq!(count(&fake, "bg_set_power"), 2, "{:?}", fake.log());
    assert!(pending(&e.store).is_empty());
    // A dropped idle connection is not a failure, wherever the worker notices it.
    assert!(!log_text(&e).contains(" WARN "), "{}", log_text(&e));
}

#[test]
fn stale_seq_not_confirmed() {
    let fake = FakeBulb::start();
    fake.set_delay(Duration::from_millis(200));
    let e = env(100, 1000);
    let lock = client(&e.store, &[PartValue::Main(Main::On)]).unwrap();
    let h = spawn(&e, lock, fake.port());
    assert!(wait_until(JOIN, || count(&fake, "set_power") >= 1));
    // Main(On) is one command: this lands while its reply is pending, after the last re-snapshot.
    assert!(client(&e.store, &[PartValue::Main(Main::Off)]).is_none(), "worker gone");
    join(h, JOIN);
    let off = entry("set_power", json!(["off", "smooth", 500]));
    assert!(fake.log().contains(&off), "{:?}", fake.log());
    assert_eq!(fake.props()["power"], json!("off"));
    assert!(pending(&e.store).is_empty());
}

#[test]
fn unreachable_expires() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let e = env(100, 500);
    let lock = client(&e.store, &[PartValue::Main(Main::On)]).unwrap();
    let t0 = Instant::now();
    join(spawn(&e, lock, port), JOIN);
    let took = t0.elapsed();
    assert!(took < Duration::from_millis(1500), "{took:?}");
    assert!(pending(&e.store).is_empty());
    assert!(log_text(&e).contains(" WARN "), "{}", log_text(&e));
    assert!(e.store.try_worker_lock().unwrap().is_some());
}

#[test]
fn future_timestamp_expires() {
    // A state file that survived a reboot: CLOCK_MONOTONIC restarted, so the
    // pending part's ts_ms lies far in the future.
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let e = env(100, 500);
    let lock = {
        let l = e.store.lock().unwrap();
        let mut s = l.read();
        s.merge(&[PartValue::Main(Main::On)], mono_ms() + 10_000_000);
        l.write(&s).unwrap();
        e.store.try_worker_lock().unwrap().unwrap()
    };
    let t0 = Instant::now();
    join(spawn(&e, lock, port), JOIN);
    assert!(t0.elapsed() < Duration::from_millis(1500), "{:?}", t0.elapsed());
    assert!(pending(&e.store).is_empty());
    let text = log_text(&e);
    assert!(text.contains(" WARN ") && text.contains("expired"), "{text}");
}

#[test]
fn closing_bulb_gets_backoff() {
    // Accepts and immediately closes every connection.
    // Blocking accept, so the close usually lands before the worker's first
    // pre-command drain (the fresh-connection EOF path), else at send.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let acceptor = {
        let (accepted, stop) = (accepted.clone(), stop.clone());
        thread::spawn(move || {
            for c in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                if c.is_ok() {
                    accepted.fetch_add(1, Ordering::SeqCst);
                }
            }
        })
    };
    let e = env(100, 1000);
    let lock = client(&e.store, &[PartValue::Main(Main::On)]).unwrap();
    let t0 = Instant::now();
    let h = spawn(&e, lock, port);
    thread::sleep(Duration::from_millis(1000));
    let in_first_second = accepted.load(Ordering::SeqCst);
    join(h, JOIN);
    let took = t0.elapsed();
    stop.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(("127.0.0.1", port)); // wake the acceptor
    acceptor.join().unwrap();
    // Backoff 0.5 s then 1 s: about 2 connections before the part expires.
    assert!(in_first_second <= 5, "{in_first_second} connections in 1 s");
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert!(pending(&e.store).is_empty());
    let text = log_text(&e);
    assert!(text.contains(" WARN ") && text.contains("expired"), "{text}");
}

#[test]
fn app_change_breaks_skip() {
    let fake = FakeBulb::start();
    let e = env(500, 1000);
    let lock = client(&e.store, &[PartValue::Ambient(Ambient::Off)]).unwrap();
    let h = spawn(&e, lock, fake.port());
    assert!(wait_until(JOIN, || count(&fake, "bg_set_power") == 1
        && pending(&e.store).is_empty()));
    fake.external_change(json!({"bg_power": "on"}));
    assert!(client(&e.store, &[PartValue::Ambient(Ambient::Off)]).is_none(), "worker gone");
    join(h, JOIN);
    assert_eq!(count(&fake, "bg_set_power"), 2, "{:?}", fake.log());
    assert_eq!(fake.props()["bg_power"], json!("off"));
}

#[test]
fn dependency_drop_confirms() {
    let fake = FakeBulb::start();
    let e = env(100, 1000);
    let lock = client(&e.store, &[PartValue::Main(Main::Off), PartValue::Ct(3000)]).unwrap();
    join(spawn(&e, lock, fake.port()), JOIN);
    assert_eq!(fake.log(), vec![entry("set_power", json!(["off", "smooth", 500]))]);
    assert!(pending(&e.store).is_empty());
    let text = log_text(&e);
    assert!(text.lines().any(|l| l.contains(" INFO ") && l.contains("ct")), "{text}");
}

#[test]
fn in_flight_job_rechecks_dependencies() {
    // The bulb is not listening yet, so the worker sits in connect with the
    // ct job already picked; main=off lands meanwhile and must drop it.
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let e = env(100, 10_000);
    let lock = client(&e.store, &[PartValue::Ct(3000)]).unwrap();
    let h = spawn(&e, lock, port);
    thread::sleep(Duration::from_millis(150));
    assert!(client(&e.store, &[PartValue::Main(Main::Off)]).is_none(), "worker gone");
    let fake = FakeBulb::start_on(port);
    join(h, JOIN);
    assert_eq!(count(&fake, "set_ct_abx"), 0, "{:?}", fake.log());
    assert_eq!(fake.log(), vec![entry("set_power", json!(["off", "smooth", 500]))]);
    assert!(pending(&e.store).is_empty());
}

#[test]
fn store_error_exit_names_pending() {
    use std::os::unix::fs::PermissionsExt;
    let fake = FakeBulb::start();
    fake.set_delay(Duration::from_millis(200));
    let e = env(100, 10_000);
    let lock = client(&e.store, &[PartValue::Main(Main::On)]).unwrap();
    let h = spawn(&e, lock, fake.port());
    assert!(wait_until(JOIN, || count(&fake, "set_power") >= 1));
    // The lock files exist, so locking still works, but the confirming write
    // cannot create its temp file: a state store error.
    let dir = e.store.dir.clone();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let probe = dir.join("probe");
    let writable = std::fs::File::create(&probe).is_ok();
    join(h, JOIN);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    if writable {
        eprintln!("skipped: read-only dir still writable (root?)");
        return;
    }
    let text = log_text(&e);
    assert!(
        text.lines().any(|l| l.contains(" WARN ") && l.contains("state store error")),
        "{text}"
    );
    assert!(
        text.lines().any(|l| l.contains(" WARN ") && l.contains("pending: main=on")),
        "{text}"
    );
    assert_eq!(pending(&e.store), vec![PartKind::Main]);
    assert!(e.store.try_worker_lock().unwrap().is_some());
}

#[test]
fn exit_protocol_no_lost_request() {
    let fake = FakeBulb::start();
    // Expiry is generous so a slow machine cannot expire the final request.
    let e = env(5, 10_000);
    let mut rng = (mono_ms() | 1) as u32;
    let mut workers = Vec::new();
    let mut last = 0;
    // n runs 1..=200 so the last value (1) differs from the fake's initial bright (100).
    for n in 1..=200u32 {
        last = (n % 100 + 1) as u8;
        if let Some(lock) = client(&e.store, &[PartValue::Main(Main::Normal(last))]) {
            workers.push(spawn(&e, lock, fake.port()));
        }
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        thread::sleep(Duration::from_millis((rng % 11) as u64));
        // Invariant at every step, not only the last: pending work implies a live worker.
        let l = e.store.lock().unwrap();
        if let Some(free) = e.store.try_worker_lock().unwrap() {
            let lost = l.read().pending();
            free.release();
            assert!(lost.is_empty(), "request lost at n={n}: {lost:?} pending, no worker");
        }
        drop(l);
    }
    assert!(workers.len() >= 2, "exit protocol not exercised: {} worker(s)", workers.len());
    for h in workers {
        join(h, JOIN);
    }
    // A worker closes its connection before handing worker.lock on, so the
    // handoffs above never overlapped two connections.
    assert_eq!(fake.peak_connections(), 1);
    assert_eq!(last, 1);
    assert_eq!(fake.props()["bright"], json!(last.to_string()));
    assert!(pending(&e.store).is_empty());
    assert!(e.store.try_worker_lock().unwrap().is_some());
}

#[test]
fn connection_closed_before_worker_lock_handoff() {
    let fake = FakeBulb::start();
    let e = env(5, 10_000);
    for n in 1..=30u8 {
        let lock = client(&e.store, &[PartValue::Main(Main::Normal(n))]).expect("worker lock");
        let h = spawn(&e, lock, fake.port());
        assert!(wait_until(JOIN, || count(&fake, "set_bright") >= n as usize));
        // Play the successor: take worker.lock the moment it is handed on. By
        // then the previous worker's connection must already be closed.
        let deadline = Instant::now() + JOIN;
        let free = loop {
            if let Some(l) = e.store.try_worker_lock().unwrap() {
                break l;
            }
            assert!(Instant::now() < deadline, "worker kept the lock");
            std::hint::spin_loop();
        };
        let open = !fake.wait_connections(0, Duration::ZERO);
        free.release();
        join(h, JOIN);
        assert!(!open, "handoff {n}: worker.lock free while the connection was open");
    }
}
