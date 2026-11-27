//! A single TCP connection to a bulb: request/reply with id matching, plus push absorption.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::plan::{Cmd, Record};

#[derive(Debug, thiserror::Error)]
pub enum CmdError {
    #[error("bulb error: {0}")]
    Bulb(String),
    #[error("timed out waiting for reply")]
    Timeout,
    #[error("io error: {0}")]
    Io(#[from] io::Error),
}

pub struct Conn {
    stream: TcpStream,
    buf: Vec<u8>,
    next_id: u64,
}

/// Connects, retrying until `give_up_at`. Always makes at least one attempt.
pub fn connect(host: &str, port: u16, attempt: Duration, give_up_at: Instant) -> io::Result<Conn> {
    let mut last = io::Error::new(io::ErrorKind::TimedOut, "connect timed out");
    loop {
        let remaining = give_up_at.saturating_duration_since(Instant::now());
        let per_try = attempt.min(remaining).max(Duration::from_millis(1));
        match (host, port).to_socket_addrs() {
            Ok(addrs) => {
                for addr in addrs {
                    match TcpStream::connect_timeout(&addr, per_try) {
                        Ok(stream) => {
                            stream.set_nodelay(true)?;
                            return Ok(Conn { stream, buf: Vec::new(), next_id: 1 });
                        }
                        Err(e) => last = e,
                    }
                }
            }
            Err(e) => last = e,
        }
        let remaining = give_up_at.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(last);
        }
        thread::sleep(remaining.min(Duration::from_millis(50)));
        if Instant::now() >= give_up_at {
            return Err(last);
        }
    }
}

enum Line {
    Push,
    Reply(u64, Result<(), String>),
    Ignored,
}

fn parse_line(line: &[u8], rec: &mut Record) -> Line {
    let Ok(v) = serde_json::from_slice::<Value>(line) else { return Line::Ignored };
    if v["method"] == "props" {
        if let Some(p) = v["params"].as_object() {
            rec.apply_push(p);
            return Line::Push;
        }
        return Line::Ignored;
    }
    let Some(id) = v["id"].as_u64() else { return Line::Ignored };
    if let Some(e) = v.get("error") {
        let msg = e["message"].as_str().map(str::to_string).unwrap_or_else(|| e.to_string());
        return Line::Reply(id, Err(msg));
    }
    if v.get("result").is_some() {
        return Line::Reply(id, Ok(()));
    }
    Line::Ignored
}

impl Conn {
    /// Pops the next complete line from the buffer, without its line ending.
    fn take_line(&mut self) -> Option<Vec<u8>> {
        let pos = self.buf.iter().position(|&b| b == b'\n')?;
        let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Some(line)
    }

    /// Reads once, waiting at most until `deadline`. `Ok(false)` means the deadline passed.
    fn fill(&mut self, deadline: Instant) -> io::Result<bool> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        self.stream.set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
        let mut tmp = [0u8; 4096];
        match self.stream.read(&mut tmp) {
            Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                self.buf.extend_from_slice(&tmp[..n]);
                Ok(true)
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// Sends `cmd` and waits (for the whole `timeout`) for the reply with its id.
    pub fn send(&mut self, cmd: &Cmd, rec: &mut Record, timeout: Duration) -> Result<(), CmdError> {
        let deadline = Instant::now() + timeout;
        let id = self.next_id;
        self.next_id += 1;
        let req = serde_json::json!({"id": id, "method": cmd.method, "params": cmd.params});
        self.stream.set_write_timeout(Some(timeout.max(Duration::from_millis(1))))?;
        match self.stream.write_all(format!("{}\r\n", req).as_bytes()) {
            Ok(()) => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                return Err(CmdError::Timeout)
            }
            Err(e) => return Err(e.into()),
        }
        loop {
            while let Some(line) = self.take_line() {
                if let Line::Reply(rid, res) = parse_line(&line, rec) {
                    if rid != id {
                        continue;
                    }
                    return match res {
                        Ok(()) => {
                            rec.apply_ok(cmd);
                            Ok(())
                        }
                        Err(m) => Err(CmdError::Bulb(m)),
                    };
                }
            }
            if !self.fill(deadline)? {
                return Err(CmdError::Timeout);
            }
        }
    }

    /// Absorbs pushes for up to `max`. EOF is `Err(UnexpectedEof)`.
    pub fn pump(&mut self, rec: &mut Record, max: Duration) -> io::Result<()> {
        let deadline = Instant::now() + max;
        loop {
            while let Some(line) = self.take_line() {
                parse_line(&line, rec);
            }
            if !self.fill(deadline)? {
                return Ok(());
            }
        }
    }

    /// Absorbs pushes that have already arrived, without waiting. EOF is `Err(UnexpectedEof)`.
    pub fn drain(&mut self, rec: &mut Record) -> io::Result<()> {
        self.stream.set_nonblocking(true)?;
        let mut tmp = [0u8; 4096];
        let res = loop {
            match self.stream.read(&mut tmp) {
                Ok(0) => break Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => break Err(e),
            }
        };
        self.stream.set_nonblocking(false)?;
        while let Some(line) = self.take_line() {
            parse_line(&line, rec);
        }
        res
    }
}
