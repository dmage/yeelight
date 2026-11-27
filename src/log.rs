//! Append-only event log: `<RFC3339 local time> <LEVEL> <host> <msg>` per line.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// The log is truncated at open when it is larger than this.
pub const MAX_BYTES: u64 = 1024 * 1024;

/// Never fails: if the file cannot be opened or written, lines go to stderr.
pub struct Log {
    file: Option<File>,
}

impl Log {
    pub fn open(path: &Path) -> Log {
        // O_APPEND, so lines from concurrent workers never overwrite each other.
        let file = OpenOptions::new().create(true).append(true).open(path).ok();
        if let Some(f) = &file {
            if f.metadata().map_or(false, |m| m.len() > MAX_BYTES) {
                let _ = f.set_len(0);
            }
        }
        Log { file }
    }

    pub fn info(&mut self, host: &str, msg: &str) {
        self.line("INFO", host, msg);
    }

    pub fn warn(&mut self, host: &str, msg: &str) {
        self.line("WARN", host, msg);
    }

    fn line(&mut self, level: &str, host: &str, msg: &str) {
        let msg = msg.replace(['\r', '\n'], " ");
        let line = format!("{} {level} {host} {msg}\n", now_rfc3339());
        let written = match &mut self.file {
            Some(f) => f.write_all(line.as_bytes()).is_ok(),
            None => false,
        };
        if !written {
            let _ = io::stderr().write_all(line.as_bytes());
        }
    }
}

/// Current local time as RFC 3339 with milliseconds, e.g. `2026-11-27T21:04:05.123+03:00`.
pub fn now_rfc3339() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    // `as _` takes time_t from the localtime_r signature without naming the
    // `libc::time_t` alias, which is deprecated on musl.
    let secs = now.as_secs() as _;
    // SAFETY: localtime_r/gmtime_r only write into the provided tm.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let local = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if !local {
        tm = unsafe { std::mem::zeroed() };
        unsafe { libc::gmtime_r(&secs, &mut tm) };
        tm.tm_gmtoff = 0;
    }
    let off = tm.tm_gmtoff;
    let (sign, off) = if off < 0 { ('-', -off) } else { ('+', off) };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}{}{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        now.subsec_millis(),
        sign,
        off / 3600,
        off % 3600 / 60,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn is_rfc3339(s: &str) -> bool {
        let b = s.as_bytes();
        let digits = |r: std::ops::Range<usize>| r.into_iter().all(|i| b[i].is_ascii_digit());
        b.len() == 29
            && digits(0..4)
            && b[4] == b'-'
            && digits(5..7)
            && b[7] == b'-'
            && digits(8..10)
            && b[10] == b'T'
            && digits(11..13)
            && b[13] == b':'
            && digits(14..16)
            && b[16] == b':'
            && digits(17..19)
            && b[19] == b'.'
            && digits(20..23)
            && (b[23] == b'+' || b[23] == b'-')
            && digits(24..26)
            && b[26] == b':'
            && digits(27..29)
    }

    #[test]
    fn line_format() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("y.log");
        let mut log = Log::open(&p);
        log.info("10.0.0.1", "hello\nworld");
        log.warn("10.0.0.1", "bad");
        let text = fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        let (ts, rest) = lines[0].split_once(' ').unwrap();
        assert!(is_rfc3339(ts), "{ts}");
        assert_eq!(rest, "INFO 10.0.0.1 hello world");
        assert!(lines[1].ends_with(" WARN 10.0.0.1 bad"), "{}", lines[1]);
    }

    #[test]
    fn appends_and_truncates_when_large() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("y.log");
        fs::write(&p, "old\n").unwrap();
        Log::open(&p).info("h", "new");
        assert!(fs::read_to_string(&p).unwrap().starts_with("old\n"));

        fs::write(&p, vec![b'x'; MAX_BYTES as usize + 1]).unwrap();
        Log::open(&p).info("h", "fresh");
        let text = fs::read_to_string(&p).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.ends_with(" INFO h fresh\n"));
    }

    #[test]
    fn unopenable_path_does_not_panic() {
        let d = tempfile::tempdir().unwrap();
        let log = Log::open(&d.path().join("missing/dir/y.log"));
        assert!(log.file.is_none());
    }
}
