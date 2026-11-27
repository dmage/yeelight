#![allow(dead_code)]
//! A thread-based fake Yeelight bulb for integration tests (std only).
//!
//! It keeps its own minimal props mapping on purpose; it must not reuse the
//! library's `Record`, or the tests would be tautological.

use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

struct Inner {
    props: Map<String, Value>,
    log: Vec<(String, Vec<Value>)>,
    delay: Duration,
    fail: usize,
    conns: Vec<(usize, TcpStream)>,
    next_conn: usize,
    peak: usize,
}

struct Shared {
    inner: Mutex<Inner>,
    stopped: AtomicBool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct FakeBulb {
    port: u16,
    shared: Arc<Shared>,
    listener: Option<JoinHandle<()>>,
}

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

fn text(v: &Value) -> Value {
    match v {
        Value::String(_) => v.clone(),
        other => Value::String(other.to_string()),
    }
}

fn send_line(stream: &mut TcpStream, v: &Value) {
    let _ = stream.write_all(format!("{}\r\n", v).as_bytes());
}

/// True when the peer has closed (or reset) the connection; never blocks or consumes data.
fn peer_closed(stream: &TcpStream) -> bool {
    let mut b = [0u8; 1];
    let n = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            b.as_mut_ptr() as *mut libc::c_void,
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    if n == 0 {
        return true;
    }
    if n < 0 {
        let e = std::io::Error::last_os_error().kind();
        return e != std::io::ErrorKind::WouldBlock && e != std::io::ErrorKind::Interrupted;
    }
    false
}

fn prune(inner: &mut Inner) {
    inner.conns.retain(|(_, c)| !peer_closed(c));
}

fn push_all(inner: &mut Inner, changed: Map<String, Value>) {
    if changed.is_empty() {
        return;
    }
    let msg = json!({"method": "props", "params": changed});
    for (_, c) in inner.conns.iter_mut() {
        send_line(c, &msg);
    }
}

/// Applies a command to the fake's props; returns the changed props, or None for an unknown method.
fn apply(props: &mut Map<String, Value>, method: &str, p: &[Value]) -> Option<Map<String, Value>> {
    let mut want: Vec<(&str, Value)> = Vec::new();
    match method {
        "set_power" => {
            want.push(("power", text(p.first()?)));
            match p.get(3).and_then(Value::as_u64) {
                Some(5) => want.push(("active_mode", s("1"))),
                Some(1) => want.push(("active_mode", s("0"))),
                _ => {}
            }
        }
        "set_bright" => {
            let key = if props.get("active_mode") == Some(&s("1")) { "nl_br" } else { "bright" };
            want.push((key, text(p.first()?)));
        }
        "set_ct_abx" => want.push(("ct", text(p.first()?))),
        "bg_set_power" => want.push(("bg_power", text(p.first()?))),
        "bg_set_bright" => want.push(("bg_bright", text(p.first()?))),
        "bg_set_hsv" => {
            want.push(("bg_hue", text(p.first()?)));
            want.push(("bg_sat", text(p.get(1)?)));
        }
        _ => return None,
    }
    let mut changed = Map::new();
    for (k, v) in want {
        if props.get(k) != Some(&v) {
            props.insert(k.to_string(), v.clone());
            changed.insert(k.to_string(), v);
        }
    }
    Some(changed)
}

fn handle_line(shared: &Shared, conn_id: usize, line: &str) {
    let Ok(req) = serde_json::from_str::<Value>(line) else { return };
    let id = req["id"].clone();
    let method = req["method"].as_str().unwrap_or("").to_string();
    let params = req["params"].as_array().cloned().unwrap_or_default();
    let delay = {
        let mut g = shared.lock();
        g.log.push((method.clone(), params.clone()));
        g.delay
    };
    if !delay.is_zero() {
        thread::sleep(delay);
    }
    let mut g = shared.lock();
    let (reply, changed) = if g.fail > 0 {
        g.fail -= 1;
        (json!({"id": id, "error": {"code": -1, "message": "client quota exceeded"}}), Map::new())
    } else {
        match apply(&mut g.props, &method, &params) {
            Some(ch) => (json!({"id": id, "result": ["ok"]}), ch),
            None => (json!({"id": id, "error": {"code": -1, "message": "unsupported method"}}), Map::new()),
        }
    };
    if let Some((_, c)) = g.conns.iter_mut().find(|(i, _)| *i == conn_id) {
        send_line(c, &reply);
    }
    push_all(&mut g, changed);
}

fn serve(shared: Arc<Shared>, conn_id: usize, stream: TcpStream) {
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        if !line.trim().is_empty() {
            handle_line(&shared, conn_id, line.trim());
        }
    }
    shared.lock().conns.retain(|(i, _)| *i != conn_id);
}

impl FakeBulb {
    pub fn start() -> FakeBulb {
        FakeBulb::start_on(0)
    }

    /// Listens on `port` (0 picks a free one), e.g. one a worker is already
    /// trying to connect to.
    pub fn start_on(port: u16) -> FakeBulb {
        let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind fake bulb");
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let props = [
            ("power", "off"),
            ("active_mode", "0"),
            ("bright", "100"),
            ("nl_br", "1"),
            ("ct", "4000"),
            ("bg_power", "off"),
            ("bg_bright", "100"),
            ("bg_hue", "0"),
            ("bg_sat", "0"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), s(v)))
        .collect();
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                props,
                log: Vec::new(),
                delay: Duration::ZERO,
                fail: 0,
                conns: Vec::new(),
                next_conn: 0,
                peak: 0,
            }),
            stopped: AtomicBool::new(false),
        });
        let sh = shared.clone();
        let handle = thread::spawn(move || {
            while !sh.stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_nodelay(true);
                        let Ok(writer) = stream.try_clone() else { continue };
                        let id = {
                            let mut g = sh.lock();
                            prune(&mut g);
                            let id = g.next_conn;
                            g.next_conn += 1;
                            g.conns.push((id, writer));
                            g.peak = g.peak.max(g.conns.len());
                            id
                        };
                        let sh2 = sh.clone();
                        thread::spawn(move || serve(sh2, id, stream));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(2)),
                }
            }
        });
        FakeBulb { port, shared, listener: Some(handle) }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn log(&self) -> Vec<(String, Vec<Value>)> {
        self.shared.lock().log.clone()
    }

    pub fn props(&self) -> Map<String, Value> {
        self.shared.lock().props.clone()
    }

    pub fn set_delay(&self, d: Duration) {
        self.shared.lock().delay = d;
    }

    pub fn fail_next(&self, n: usize) {
        self.shared.lock().fail = n;
    }

    pub fn drop_all(&self) {
        let mut g = self.shared.lock();
        for (_, c) in g.conns.drain(..) {
            let _ = c.shutdown(Shutdown::Both);
        }
    }

    pub fn external_change(&self, props: Value) {
        let mut g = self.shared.lock();
        let mut changed = Map::new();
        for (k, v) in props.as_object().expect("object").iter() {
            let v = text(v);
            g.props.insert(k.clone(), v.clone());
            changed.insert(k.clone(), v);
        }
        push_all(&mut g, changed);
    }

    /// Waits until exactly `n` connections are open (peers still connected); false on timeout.
    pub fn wait_connections(&self, n: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            {
                let mut g = self.shared.lock();
                prune(&mut g);
                if g.conns.len() == n {
                    return true;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Max simultaneously open connections since start.
    pub fn peak_connections(&self) -> usize {
        self.shared.lock().peak
    }

    pub fn stop(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        if let Some(h) = self.listener.take() {
            let _ = h.join();
        }
        self.drop_all();
    }
}

impl Drop for FakeBulb {
    fn drop(&mut self) {
        self.stop();
    }
}
