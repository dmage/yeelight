//! End-to-end tests: the real binary against the fake bulb.

mod common;

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::FakeBulb;
use serde_json::{json, Value};
use yeelight::cli::{Main, PartKind, PartValue};
use yeelight::state::{State, Store};

const HOST: &str = "127.0.0.1";
const QUIET: Duration = Duration::from_secs(8);

struct Env {
    dir: tempfile::TempDir,
    port: u16,
}

impl Env {
    fn new(fake: &FakeBulb) -> Env {
        Env { dir: tempfile::tempdir().unwrap(), port: fake.port() }
    }

    fn state_dir(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn log_path(&self) -> PathBuf {
        self.dir.path().join("yeelight.log")
    }

    fn store(&self) -> Store {
        Store { dir: self.state_dir(), host: HOST.to_string() }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_yeelight"));
        c.arg(HOST)
            .args(args)
            .arg(format!("--port={}", self.port))
            .arg(format!("--state-dir={}", self.state_dir().display()))
            .arg(format!("--log={}", self.log_path().display()))
            .arg("--linger-ms=100")
            .arg("--expiry-ms=3000")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    /// Runs the client and reads stdout and stderr to EOF.
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run client")
    }

    fn state(&self) -> State {
        self.store().lock().unwrap().read()
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(self.log_path()).unwrap_or_default()
    }

    /// Nothing pending and no worker holds the lock. Only call with no client running.
    fn quiet(&self) -> bool {
        if !self.state().pending().is_empty() {
            return false;
        }
        match self.store().try_worker_lock().unwrap() {
            Some(l) => {
                l.release();
                true
            }
            None => false,
        }
    }

    fn wait_quiet(&self) {
        assert!(
            wait_until(QUIET, || self.quiet()),
            "no quiet within {QUIET:?}; state {:?}; log:\n{}",
            self.state(),
            self.log_text()
        );
    }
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
        thread::sleep(Duration::from_millis(5));
    }
}

fn has(fake: &FakeBulb, method: &str) -> bool {
    fake.log().iter().any(|(m, _)| m == method)
}

#[test]
fn client_returns_immediately_with_eof() {
    let fake = FakeBulb::start();
    fake.set_delay(Duration::from_secs(2));
    let e = Env::new(&fake);

    let start = Instant::now();
    let mut child = e.command(&["--main=normal:10"]).spawn().unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    // Reading to EOF is what Home Assistant waits for; a worker holding the
    // pipes would make these block until it exits.
    child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    child.stderr.take().unwrap().read_to_end(&mut err).unwrap();
    let status = child.wait().unwrap();
    let took = start.elapsed();
    assert!(took < Duration::from_millis(300), "client took {took:?}");
    assert!(status.success(), "{status:?}: {}", String::from_utf8_lossy(&err));

    assert!(
        wait_until(Duration::from_secs(3), || has(&fake, "set_power")),
        "the worker sent nothing; log:\n{}",
        e.log_text()
    );
    // Let the retry succeed so the worker exits before the temp dir goes.
    fake.set_delay(Duration::ZERO);
    e.wait_quiet();
    assert_eq!(fake.props()["bright"], json!("10"));
}

#[test]
fn bad_args_exit_2() {
    let fake = FakeBulb::start();
    let e = Env::new(&fake);
    let out = e.run(&["--main=moonlight:0"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(!out.stderr.is_empty());
    assert!(!e.state_dir().join(format!("{HOST}.state")).exists());
    assert!(fake.log().is_empty());
}

#[test]
fn help_and_version_go_to_stdout() {
    for flag in ["--help", "--version"] {
        let out = Command::new(env!("CARGO_BIN_EXE_yeelight")).arg(flag).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{flag}");
        assert!(!out.stdout.is_empty(), "{flag}");
        assert!(out.stderr.is_empty(), "{flag}");
    }
}

#[test]
fn burst_of_clients_one_worker() {
    let fake = FakeBulb::start();
    let e = Env::new(&fake);

    let children: Vec<_> = (1..=20)
        .map(|i| e.command(&[&format!("--main=normal:{i}")]).spawn().unwrap())
        .collect();
    for c in children {
        let out = c.wait_with_output().unwrap();
        assert!(out.status.success(), "{:?}", String::from_utf8_lossy(&out.stderr));
    }
    e.wait_quiet();

    let s = e.state();
    assert_eq!(s.seq, 20);
    let main = &s.parts[&PartKind::Main];
    assert_eq!(main.seq, 20);
    let PartValue::Main(Main::Normal(b)) = main.value else {
        panic!("unexpected {:?}", main.value)
    };
    assert_eq!(fake.props()["bright"], json!(b.to_string()));
    assert_eq!(fake.props()["power"], json!("on"));
    assert_eq!(fake.peak_connections(), 1);
}

fn is_on_cmd((method, params): &(String, Vec<Value>)) -> bool {
    match method.as_str() {
        "set_power" | "bg_set_power" => params.first() == Some(&json!("on")),
        "set_bright" | "bg_set_bright" => true,
        _ => false,
    }
}

#[test]
fn on_then_urgent_off() {
    let fake = FakeBulb::start();
    fake.set_delay(Duration::from_millis(100));
    let e = Env::new(&fake);

    // The brief's `--ambient=0` is rejected by the parser (1-100), so use 10.
    assert!(e.run(&["--main=moonlight:50", "--ambient=10"]).status.success());
    thread::sleep(Duration::from_millis(10));
    assert!(e.run(&["--main=off", "--ambient=off"]).status.success());
    // The off request is written: the worker re-reads the state before every
    // command, so nothing of the "on" request may follow.
    let written_at = fake.log().len();

    e.wait_quiet();
    let props = fake.props();
    assert_eq!(props["power"], json!("off"));
    assert_eq!(props["bg_power"], json!("off"));
    let log = fake.log();
    assert!(
        log[..written_at].iter().any(is_on_cmd),
        "the worker had not started the on request, so nothing was superseded: {log:?}"
    );
    let late: Vec<_> = log[written_at..].iter().filter(|c| is_on_cmd(c)).collect();
    assert!(late.is_empty(), "on commands after the off request: {late:?}; all: {log:?}");
}

#[test]
fn corrupt_state_warns_and_recovers() {
    let fake = FakeBulb::start();
    let e = Env::new(&fake);
    std::fs::create_dir_all(e.state_dir()).unwrap();
    std::fs::write(e.state_dir().join(format!("{HOST}.state")), "{garbage").unwrap();
    let out = e.run(&["--main=normal:10"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    e.wait_quiet();
    assert_eq!(fake.props()["bright"], json!("10"));
    let text = e.log_text();
    assert!(
        text.lines().any(|l| l.contains(" WARN ") && l.contains("corrupt")),
        "{text}"
    );
}
