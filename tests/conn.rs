mod common;

use std::thread;
use std::time::{Duration, Instant};

use common::FakeBulb;
use serde_json::{json, Value};
use yeelight::conn::{connect, CmdError};
use yeelight::plan::{Cmd, Record};

const ATTEMPT: Duration = Duration::from_millis(300);
const REPLY: Duration = Duration::from_millis(500);

fn conn_to(f: &FakeBulb) -> yeelight::conn::Conn {
    connect("127.0.0.1", f.port(), ATTEMPT, Instant::now() + Duration::from_secs(2)).unwrap()
}

fn power_on() -> Cmd {
    Cmd { method: "set_power", params: vec![json!("on"), json!("smooth"), json!(500)] }
}

#[test]
fn send_ok_updates_record() {
    let fake = FakeBulb::start();
    let mut c = conn_to(&fake);
    let mut rec = Record::default();
    c.send(&power_on(), &mut rec, REPLY).unwrap();
    assert_eq!(rec.get("power"), Some("on"));
    assert_eq!(fake.props()["power"], json!("on"));
    assert_eq!(fake.log(), vec![("set_power".to_string(), power_on().params)]);
}

#[test]
fn bulb_error_is_err() {
    let fake = FakeBulb::start();
    fake.fail_next(1);
    let mut c = conn_to(&fake);
    let mut rec = Record::default();
    match c.send(&power_on(), &mut rec, REPLY) {
        Err(CmdError::Bulb(m)) => assert!(m.contains("quota"), "{m}"),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(rec.get("power"), None);
    assert_eq!(fake.props()["power"], json!("off"));
}

#[test]
fn slow_reply_times_out() {
    let fake = FakeBulb::start();
    fake.set_delay(Duration::from_secs(1));
    let mut c = conn_to(&fake);
    let mut rec = Record::default();
    let t = Instant::now();
    assert!(matches!(c.send(&power_on(), &mut rec, REPLY), Err(CmdError::Timeout)));
    assert!(t.elapsed() < Duration::from_millis(900));
    assert_eq!(rec.get("power"), None);
}

#[test]
fn stale_reply_after_timeout_is_ignored() {
    let fake = FakeBulb::start();
    fake.set_delay(Duration::from_millis(700));
    let mut c = conn_to(&fake);
    let mut rec = Record::default();
    assert!(matches!(c.send(&power_on(), &mut rec, REPLY), Err(CmdError::Timeout)));
    fake.set_delay(Duration::ZERO);
    // The stale reply (id 1) arrives while waiting for id 2 and must be skipped.
    let off = Cmd { method: "set_power", params: vec![json!("off"), json!("smooth"), json!(500)] };
    c.send(&off, &mut rec, Duration::from_millis(1500)).unwrap();
    assert_eq!(rec.get("power"), Some("off"));
}

#[test]
fn push_reaches_record() {
    let fake = FakeBulb::start();
    let mut c = conn_to(&fake);
    let mut rec = Record::default();
    thread::scope(|s| {
        s.spawn(|| {
            thread::sleep(Duration::from_millis(50));
            fake.external_change(json!({"bg_power": "on"}));
        });
        c.pump(&mut rec, Duration::from_millis(400)).unwrap();
    });
    assert_eq!(rec.get("bg_power"), Some("on"));
}

#[test]
fn own_command_push_is_absorbed() {
    let fake = FakeBulb::start();
    let mut c = conn_to(&fake);
    let mut rec = Record::default();
    let cmd = Cmd { method: "bg_set_hsv", params: vec![json!(120), json!(50), json!("smooth"), json!(500)] };
    c.send(&cmd, &mut rec, REPLY).unwrap();
    c.pump(&mut rec, Duration::from_millis(100)).unwrap();
    assert_eq!(rec.get("bg_hue"), Some("120"));
    assert_eq!(rec.get("bg_sat"), Some("50"));
    assert_eq!(fake.props()["bg_hue"], Value::String("120".into()));
}

#[test]
fn connect_gives_up() {
    let mut fake = FakeBulb::start();
    let port = fake.port();
    fake.stop();
    let t = Instant::now();
    let r = connect("127.0.0.1", port, ATTEMPT, Instant::now() + Duration::from_millis(400));
    assert!(r.is_err());
    assert!(t.elapsed() < Duration::from_secs(1), "took {:?}", t.elapsed());
}

#[test]
fn drop_is_eof() {
    let fake = FakeBulb::start();
    let mut c = conn_to(&fake);
    let mut rec = Record::default();
    thread::scope(|s| {
        s.spawn(|| {
            thread::sleep(Duration::from_millis(50));
            fake.drop_all();
        });
        let e = c.pump(&mut rec, Duration::from_secs(2)).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
    });
}

#[test]
fn send_after_drop_is_io_error() {
    let fake = FakeBulb::start();
    let mut c = conn_to(&fake);
    let mut rec = Record::default();
    thread::sleep(Duration::from_millis(50)); // let the fake register the connection
    fake.drop_all();
    thread::sleep(Duration::from_millis(50));
    assert!(matches!(c.send(&power_on(), &mut rec, REPLY), Err(CmdError::Io(_))));
}

#[test]
fn fake_tracks_peak_connections() {
    let fake = FakeBulb::start();
    let _a = conn_to(&fake);
    let _b = conn_to(&fake);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(fake.peak_connections(), 2);
}
