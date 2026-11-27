//! Pure command planning and the per-connection session record.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::cli::{Ambient, Main, PartKind, PartValue};
use crate::state::State;

#[derive(Debug, Clone, PartialEq)]
pub struct Cmd {
    pub method: &'static str,
    pub params: Vec<Value>,
}

fn cmd(method: &'static str, mut params: Vec<Value>) -> Cmd {
    params.push(json!("smooth"));
    params.push(json!(500));
    Cmd { method, params }
}

fn power_cmd(method: &'static str, on: bool, mode: Option<u8>) -> Cmd {
    let mut c = cmd(method, vec![json!(if on { "on" } else { "off" })]);
    if let Some(m) = mode {
        c.params.push(json!(m));
    }
    c
}

/// Commands for one part. `None` means the part is dropped by a dependency rule.
pub fn commands(kind: PartKind, desired: &State) -> Option<Vec<Cmd>> {
    let Some(part) = desired.parts.get(&kind) else {
        return Some(vec![]);
    };
    match &part.value {
        PartValue::Main(m) => Some(match m {
            Main::Off => vec![power_cmd("set_power", false, None)],
            Main::On => vec![power_cmd("set_power", true, None)],
            Main::Moonlight(v) => vec![
                power_cmd("set_power", true, Some(5)),
                cmd("set_bright", vec![json!(*v)]),
            ],
            Main::Normal(v) => vec![
                power_cmd("set_power", true, Some(1)),
                cmd("set_bright", vec![json!(*v)]),
            ],
        }),
        PartValue::Ct(k) => {
            if let Some(PartValue::Main(m)) = desired.parts.get(&PartKind::Main).map(|p| &p.value) {
                if matches!(m, Main::Off | Main::Moonlight(_)) {
                    return None;
                }
            }
            Some(vec![cmd("set_ct_abx", vec![json!(*k)])])
        }
        PartValue::Ambient(a) => Some(match a {
            Ambient::Off => vec![power_cmd("bg_set_power", false, None)],
            Ambient::On => vec![power_cmd("bg_set_power", true, None)],
            Ambient::Bright(v) => vec![
                power_cmd("bg_set_power", true, None),
                cmd("bg_set_bright", vec![json!(*v)]),
            ],
        }),
        PartValue::AmbientHs(h) => {
            if let Some(PartValue::Ambient(Ambient::Off)) =
                desired.parts.get(&PartKind::Ambient).map(|p| &p.value)
            {
                return None;
            }
            Some(vec![cmd("bg_set_hsv", vec![json!(h.hue), json!(h.sat)])])
        }
    }
}

/// What the current connection session knows about the bulb's props.
#[derive(Debug, Default, Clone)]
pub struct Record {
    props: HashMap<String, String>,
}

fn val_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Maps a set_power mode argument to the active_mode it implies (5 -> "1", 1 -> "0").
fn mode_to_active(mode: &Value) -> Option<&'static str> {
    match mode.as_u64() {
        Some(5) => Some("1"),
        Some(1) => Some("0"),
        _ => None,
    }
}

impl Record {
    pub fn clear(&mut self) {
        self.props.clear();
    }

    pub fn apply_push(&mut self, params: &Map<String, Value>) {
        for (k, v) in params {
            self.props.insert(k.clone(), val_str(v));
        }
    }

    pub fn get(&self, prop: &str) -> Option<&str> {
        self.props.get(prop).map(String::as_str)
    }

    fn set(&mut self, prop: &str, v: &Value) {
        self.props.insert(prop.to_string(), val_str(v));
    }

    pub fn apply_ok(&mut self, c: &Cmd) {
        let p = &c.params;
        match c.method {
            "set_power" => {
                self.set("power", &p[0]);
                if p.len() == 4 {
                    if let Some(m) = mode_to_active(&p[3]) {
                        self.set("active_mode", &json!(m));
                    }
                }
            }
            "set_bright" => {
                let prop = match self.get("active_mode") {
                    Some("1") => "nl_br",
                    Some("0") => "bright",
                    _ => return,
                };
                self.set(prop, &p[0]);
            }
            "set_ct_abx" => self.set("ct", &p[0]),
            "bg_set_power" => self.set("bg_power", &p[0]),
            "bg_set_bright" => self.set("bg_bright", &p[0]),
            "bg_set_hsv" => {
                self.set("bg_hue", &p[0]);
                self.set("bg_sat", &p[1]);
            }
            _ => {}
        }
    }
}

/// True when the record already shows the command's effect. Unknown never satisfies.
pub fn satisfied(c: &Cmd, rec: &Record) -> bool {
    let p = &c.params;
    let is = |prop: &str, v: &Value| rec.get(prop) == Some(val_str(v).as_str());
    match c.method {
        "set_power" => {
            if !is("power", &p[0]) {
                return false;
            }
            if p.len() == 4 {
                mode_to_active(&p[3]).is_some_and(|m| rec.get("active_mode") == Some(m))
            } else {
                true
            }
        }
        "set_bright" => match rec.get("active_mode") {
            Some("1") => is("nl_br", &p[0]),
            Some("0") => is("bright", &p[0]),
            _ => false,
        },
        "set_ct_abx" => rec.get("active_mode") == Some("0") && is("ct", &p[0]),
        "bg_set_power" => is("bg_power", &p[0]),
        "bg_set_bright" => is("bg_bright", &p[0]),
        "bg_set_hsv" => is("bg_hue", &p[0]) && is("bg_sat", &p[1]),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Hs;

    fn st(parts: &[PartValue]) -> State {
        let mut s = State::default();
        s.merge(parts, 1);
        s
    }

    fn mk(method: &'static str, params: Value) -> Cmd {
        Cmd { method, params: params.as_array().unwrap().clone() }
    }

    fn cmds(v: PartValue) -> Vec<Cmd> {
        commands(v.kind(), &st(&[v])).unwrap()
    }

    #[test]
    fn main_moonlight_cmds() {
        assert_eq!(
            cmds(PartValue::Main(Main::Moonlight(50))),
            vec![
                mk("set_power", json!(["on", "smooth", 500, 5])),
                mk("set_bright", json!([50, "smooth", 500]))
            ]
        );
    }

    #[test]
    fn main_normal_cmds() {
        assert_eq!(
            cmds(PartValue::Main(Main::Normal(20))),
            vec![
                mk("set_power", json!(["on", "smooth", 500, 1])),
                mk("set_bright", json!([20, "smooth", 500]))
            ]
        );
    }

    #[test]
    fn main_on_cmds() {
        assert_eq!(
            cmds(PartValue::Main(Main::On)),
            vec![mk("set_power", json!(["on", "smooth", 500]))]
        );
    }

    #[test]
    fn main_off_cmds() {
        assert_eq!(
            cmds(PartValue::Main(Main::Off)),
            vec![mk("set_power", json!(["off", "smooth", 500]))]
        );
    }

    #[test]
    fn ambient_bright_cmds() {
        assert_eq!(
            cmds(PartValue::Ambient(Ambient::Bright(30))),
            vec![
                mk("bg_set_power", json!(["on", "smooth", 500])),
                mk("bg_set_bright", json!([30, "smooth", 500]))
            ]
        );
    }

    #[test]
    fn hs_cmds() {
        assert_eq!(
            cmds(PartValue::AmbientHs(Hs { hue: 20, sat: 75 })),
            vec![mk("bg_set_hsv", json!([20, 75, "smooth", 500]))]
        );
    }

    #[test]
    fn ct_dropped_unless_daylight() {
        let ct = PartValue::Ct(2700);
        for m in [Main::Moonlight(50), Main::Off] {
            assert_eq!(commands(PartKind::Ct, &st(&[PartValue::Main(m), ct.clone()])), None);
        }
        let want = Some(vec![mk("set_ct_abx", json!([2700, "smooth", 500]))]);
        for m in [Main::Normal(10), Main::On] {
            assert_eq!(commands(PartKind::Ct, &st(&[PartValue::Main(m), ct.clone()])), want);
        }
        assert_eq!(commands(PartKind::Ct, &st(&[ct])), want);
    }

    #[test]
    fn hs_dropped_when_ambient_off() {
        let s = st(&[
            PartValue::Ambient(Ambient::Off),
            PartValue::AmbientHs(Hs { hue: 20, sat: 75 }),
        ]);
        assert_eq!(commands(PartKind::AmbientHs, &s), None);
    }

    #[test]
    fn absent_part_is_empty() {
        assert_eq!(commands(PartKind::Main, &State::default()), Some(vec![]));
    }

    fn all_cmds() -> Vec<Cmd> {
        let mut v = vec![];
        for p in [
            PartValue::Main(Main::Moonlight(50)),
            PartValue::Main(Main::Normal(20)),
            PartValue::Main(Main::On),
            PartValue::Main(Main::Off),
            PartValue::Ct(2700),
            PartValue::Ambient(Ambient::Bright(30)),
            PartValue::Ambient(Ambient::On),
            PartValue::AmbientHs(Hs { hue: 20, sat: 75 }),
        ] {
            v.extend(cmds(p));
        }
        v
    }

    #[test]
    fn fresh_record_satisfies_nothing() {
        let r = Record::default();
        for c in all_cmds() {
            assert!(!satisfied(&c, &r), "{c:?}");
        }
    }

    #[test]
    fn ok_then_satisfied() {
        let mut r = Record::default();
        let cs = cmds(PartValue::Main(Main::Moonlight(50)));
        for c in &cs {
            r.apply_ok(c);
        }
        for c in &cs {
            assert!(satisfied(c, &r), "{c:?}");
        }
        assert!(!satisfied(&mk("set_bright", json!([40, "smooth", 500])), &r));
        assert_eq!(r.get("nl_br"), Some("50"));
        assert_eq!(r.get("active_mode"), Some("1"));
    }

    #[test]
    fn ok_records_other_props() {
        let mut r = Record::default();
        for c in all_cmds() {
            r.apply_ok(&c);
        }
        for (p, v) in [
            ("ct", "2700"),
            ("bg_power", "on"),
            ("bg_bright", "30"),
            ("bg_hue", "20"),
            ("bg_sat", "75"),
        ] {
            assert_eq!(r.get(p), Some(v), "{p}");
        }
        r.clear();
        assert_eq!(r.get("ct"), None);
    }

    #[test]
    fn push_invalidates() {
        let mut r = Record::default();
        for c in &cmds(PartValue::Main(Main::Moonlight(50))) {
            r.apply_ok(c);
        }
        let m: Map<String, Value> = serde_json::from_value(json!({"nl_br": "30"})).unwrap();
        r.apply_push(&m);
        assert!(!satisfied(&mk("set_bright", json!([50, "smooth", 500])), &r));
    }

    #[test]
    fn plain_on_satisfied_by_any_on() {
        let mut r = Record::default();
        let m: Map<String, Value> =
            serde_json::from_value(json!({"power": "on", "active_mode": "1"})).unwrap();
        r.apply_push(&m);
        assert!(satisfied(&mk("set_power", json!(["on", "smooth", 500])), &r));
        assert!(satisfied(&mk("set_power", json!(["on", "smooth", 500, 5])), &r));
        assert!(!satisfied(&mk("set_power", json!(["on", "smooth", 500, 1])), &r));
    }

    fn rec(v: Value) -> Record {
        let mut r = Record::default();
        r.apply_push(&serde_json::from_value(v).unwrap());
        r
    }

    #[test]
    fn ct_satisfied_conditions() {
        let ct = mk("set_ct_abx", json!([2700, "smooth", 500]));
        assert!(satisfied(&ct, &rec(json!({"active_mode": "0", "ct": "2700"}))));
        assert!(!satisfied(&ct, &rec(json!({"active_mode": "1", "ct": "2700"}))));
        assert!(!satisfied(&ct, &rec(json!({"active_mode": "0", "ct": "3000"}))));
    }

    #[test]
    fn bright_unknown_mode() {
        let b = mk("set_bright", json!([50, "smooth", 500]));
        let mut r = rec(json!({"bright": "50", "nl_br": "50"}));
        assert!(!satisfied(&b, &r));
        r.apply_ok(&b);
        assert_eq!(r.get("bright"), Some("50"));
        let mut empty = Record::default();
        empty.apply_ok(&b);
        assert_eq!(empty.get("bright"), None);
        assert_eq!(empty.get("nl_br"), None);
    }

    #[test]
    fn daylight_path() {
        let mut r = Record::default();
        let cs = cmds(PartValue::Main(Main::Normal(10)));
        for c in &cs {
            r.apply_ok(c);
        }
        assert!(cs.iter().all(|c| satisfied(c, &r)));
        assert_eq!(r.get("bright"), Some("10"));
        assert_eq!(r.get("active_mode"), Some("0"));
    }

    #[test]
    fn power_off_satisfied() {
        let off = mk("set_power", json!(["off", "smooth", 500]));
        assert!(satisfied(&off, &rec(json!({"power": "off"}))));
        assert!(!satisfied(&off, &rec(json!({"power": "on"}))));
    }
}
