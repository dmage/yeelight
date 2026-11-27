use std::{path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Main {
    Off,
    On,
    Moonlight(u8),
    Normal(u8),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ambient {
    Off,
    On,
    Bright(u8),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hs {
    pub hue: u16,
    pub sat: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartValue {
    Main(Main),
    Ct(u16),
    Ambient(Ambient),
    AmbientHs(Hs),
}

impl PartValue {
    pub fn kind(&self) -> PartKind {
        match self {
            PartValue::Main(_) => PartKind::Main,
            PartValue::Ct(_) => PartKind::Ct,
            PartValue::Ambient(_) => PartKind::Ambient,
            PartValue::AmbientHs(_) => PartKind::AmbientHs,
        }
    }
}

/// Derive order is the order in which parts are applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PartKind {
    Main,
    Ct,
    Ambient,
    AmbientHs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timings {
    pub linger: Duration,
    pub expiry: Duration,
    pub poll: Duration,
    pub reply: Duration,
    pub connect_attempt: Duration,
    pub backoff: Vec<Duration>,
}

impl Default for Timings {
    fn default() -> Self {
        let secs = Duration::from_secs;
        Timings {
            linger: secs(2),
            expiry: secs(60),
            poll: Duration::from_millis(50),
            reply: Duration::from_millis(500),
            connect_attempt: Duration::from_millis(300),
            backoff: vec![
                Duration::from_millis(500),
                secs(1),
                secs(2),
                secs(4),
                secs(8),
            ],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Args {
    pub host: String,
    pub parts: Vec<PartValue>,
    pub port: u16,
    pub state_dir: PathBuf,
    pub log: PathBuf,
    pub timings: Timings,
}

fn percent(input: &str, what: &str) -> Result<u8, String> {
    match input.parse::<u8>() {
        Ok(v @ 1..=100) => Ok(v),
        _ => Err(format!("invalid {what} {input:?}: expected 1-100")),
    }
}

fn parse_main(input: &str) -> Result<Main, String> {
    match input {
        "off" => Ok(Main::Off),
        "on" => Ok(Main::On),
        _ => match input.split_once(':') {
            Some(("moonlight", v)) => Ok(Main::Moonlight(percent(v, "brightness")?)),
            Some(("normal", v)) => Ok(Main::Normal(percent(v, "brightness")?)),
            _ => Err(format!(
                "invalid --main {input:?}: expected off, on, moonlight:V or normal:V"
            )),
        },
    }
}

fn parse_ct(input: &str) -> Result<u16, String> {
    match input.parse::<u16>() {
        Ok(v @ 1700..=6500) => Ok(v),
        _ => Err(format!("invalid --ct {input:?}: expected 1700-6500")),
    }
}

fn parse_ambient(input: &str) -> Result<Ambient, String> {
    match input {
        "off" => Ok(Ambient::Off),
        "on" => Ok(Ambient::On),
        _ => percent(input, "--ambient").map(Ambient::Bright),
    }
}

fn parse_hs(input: &str) -> Result<Hs, String> {
    let err = || format!("invalid --ambient-hs {input:?}: expected H,S with H 0-359, S 0-100");
    let (h, s) = input.split_once(',').ok_or_else(err)?;
    let hue = h
        .parse::<u16>()
        .ok()
        .filter(|h| *h <= 359)
        .ok_or_else(err)?;
    let sat = s.parse::<u8>().ok().filter(|s| *s <= 100).ok_or_else(err)?;
    Ok(Hs { hue, sat })
}

fn command() -> clap::Command {
    use clap::{value_parser, Arg, Command};

    let hidden = |name: &'static str| Arg::new(name).long(name).hide(true);
    Command::new("yeelight")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Set the desired state of a Yeelight bulb")
        .arg(Arg::new("host").required(true).help("Bulb address"))
        .arg(
            Arg::new("main")
                .long("main")
                .value_name("off|on|moonlight:V|normal:V"),
        )
        .arg(Arg::new("ct").long("ct").value_name("K"))
        .arg(Arg::new("ambient").long("ambient").value_name("off|on|V"))
        .arg(Arg::new("ambient-hs").long("ambient-hs").value_name("H,S"))
        .arg(hidden("port").value_parser(value_parser!(u16)))
        .arg(hidden("state-dir").value_parser(value_parser!(PathBuf)))
        .arg(hidden("log").value_parser(value_parser!(PathBuf)))
        .arg(hidden("linger-ms").value_parser(value_parser!(u64)))
        .arg(hidden("expiry-ms").value_parser(value_parser!(u64)))
}

/// Why `parse_args` did not produce `Args`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// `--help` or `--version`: print the text to stdout and exit 0.
    Info(String),
    /// Bad input: print the message to stderr and exit 2.
    Invalid(String),
}

impl From<String> for ParseError {
    fn from(s: String) -> Self {
        ParseError::Invalid(s)
    }
}

pub fn parse_args<I: IntoIterator<Item = String>>(argv: I) -> Result<Args, ParseError> {
    use clap::error::ErrorKind;
    let m = command().try_get_matches_from(argv).map_err(|e| match e.kind() {
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => ParseError::Info(e.to_string()),
        _ => ParseError::Invalid(e.to_string()),
    })?;
    let get = |name: &str| m.get_one::<String>(name).map(String::as_str);

    // Pushed in PartKind order, which is the apply order.
    let mut parts = Vec::new();
    if let Some(v) = get("main") {
        parts.push(PartValue::Main(parse_main(v)?));
    }
    if let Some(v) = get("ct") {
        parts.push(PartValue::Ct(parse_ct(v)?));
    }
    if let Some(v) = get("ambient") {
        parts.push(PartValue::Ambient(parse_ambient(v)?));
    }
    if let Some(v) = get("ambient-hs") {
        parts.push(PartValue::AmbientHs(parse_hs(v)?));
    }
    if parts.is_empty() {
        return Err(ParseError::Invalid(
            "at least one of --main, --ct, --ambient, --ambient-hs is required".to_string(),
        ));
    }

    let mut timings = Timings::default();
    if let Some(ms) = m.get_one::<u64>("linger-ms") {
        timings.linger = Duration::from_millis(*ms);
    }
    if let Some(ms) = m.get_one::<u64>("expiry-ms") {
        timings.expiry = Duration::from_millis(*ms);
    }

    Ok(Args {
        host: get("host").expect("required").to_string(),
        parts,
        port: m.get_one::<u16>("port").copied().unwrap_or(55443),
        state_dir: m
            .get_one::<PathBuf>("state-dir")
            .cloned()
            .unwrap_or_else(|| PathBuf::from("/tmp/yeelight")),
        log: m
            .get_one::<PathBuf>("log")
            .cloned()
            .unwrap_or_else(|| PathBuf::from("/config/yeelight.log")),
        timings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, ParseError> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    fn parts(args: &[&str]) -> Vec<PartValue> {
        let mut v = vec!["y", "10.0.0.1"];
        v.extend(args);
        parse(&v).unwrap().parts
    }

    #[test]
    fn parses_all_parts() {
        let args = parse(&[
            "y",
            "10.0.0.1",
            "--main=moonlight:50",
            "--ct=2700",
            "--ambient=30",
            "--ambient-hs=20,75",
        ])
        .unwrap();
        assert_eq!(args.host, "10.0.0.1");
        assert_eq!(
            args.parts,
            vec![
                PartValue::Main(Main::Moonlight(50)),
                PartValue::Ct(2700),
                PartValue::Ambient(Ambient::Bright(30)),
                PartValue::AmbientHs(Hs { hue: 20, sat: 75 }),
            ]
        );
    }

    #[test]
    fn parses_keywords() {
        assert_eq!(parts(&["--main=off"]), vec![PartValue::Main(Main::Off)]);
        assert_eq!(parts(&["--main=on"]), vec![PartValue::Main(Main::On)]);
        assert_eq!(
            parts(&["--main=normal:100"]),
            vec![PartValue::Main(Main::Normal(100))]
        );
        assert_eq!(
            parts(&["--ambient=off"]),
            vec![PartValue::Ambient(Ambient::Off)]
        );
        assert_eq!(
            parts(&["--ambient=on"]),
            vec![PartValue::Ambient(Ambient::On)]
        );
    }

    #[test]
    fn rejects_out_of_range() {
        for bad in [
            "--main=moonlight:0",
            "--main=normal:101",
            "--ct=1699",
            "--ct=6501",
            "--ambient=0",
            "--ambient=101",
            "--ambient-hs=360,0",
            "--ambient-hs=0,101",
            "--main=5",
        ] {
            assert!(parse(&["y", "10.0.0.1", bad]).is_err(), "{bad} accepted");
        }
    }

    #[test]
    fn requires_a_part() {
        assert!(parse(&["y", "10.0.0.1"]).is_err());
    }

    #[test]
    fn help_and_version_are_info() {
        for flag in ["--help", "--version"] {
            assert!(matches!(parse(&["y", flag]), Err(ParseError::Info(_))), "{flag}");
        }
        assert!(matches!(parse(&["y", "10.0.0.1"]), Err(ParseError::Invalid(_))));
        assert!(matches!(parse(&["y", "--bogus"]), Err(ParseError::Invalid(_))));
    }

    #[test]
    fn hidden_defaults() {
        let args = parse(&["y", "10.0.0.1", "--ct=2700"]).unwrap();
        assert_eq!(args.port, 55443);
        assert_eq!(args.state_dir, PathBuf::from("/tmp/yeelight"));
        assert_eq!(args.log, PathBuf::from("/config/yeelight.log"));
        assert_eq!(args.timings, Timings::default());

        let args = parse(&[
            "y",
            "10.0.0.1",
            "--ct=2700",
            "--linger-ms=20",
            "--expiry-ms=300",
        ])
        .unwrap();
        assert_eq!(args.timings.linger, Duration::from_millis(20));
        assert_eq!(args.timings.expiry, Duration::from_millis(300));
        assert_eq!(args.timings.poll, Timings::default().poll);
    }
}
