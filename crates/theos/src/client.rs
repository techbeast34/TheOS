//! Blocking client for the theosd bus (JSON lines over a Unix socket).
//!
//! The CLI must keep working when the daemon is down (e.g. during install or
//! when debugging the daemon itself), so `emit` failures are non-fatal.

use crate::event::Event;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

pub struct Bus {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Bus {
    pub fn connect() -> Result<Self> {
        let path = crate::paths::socket();
        let s = UnixStream::connect(&path)
            .with_context(|| format!("theosd is not reachable at {}", path.display()))?;
        Ok(Bus { reader: BufReader::new(s.try_clone()?), writer: s })
    }

    pub fn send(&mut self, req: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(req)?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        Ok(())
    }

    /// Read one JSON line. `None` on EOF.
    pub fn recv(&mut self) -> Result<Option<Value>> {
        let mut line = String::new();
        if self.reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        Ok(Some(serde_json::from_str(line.trim_end())?))
    }

    /// Send a request and wait for one reply. `timeout` of None waits forever.
    pub fn call(&mut self, req: &Value, timeout: Option<Duration>) -> Result<Value> {
        self.writer.set_read_timeout(timeout)?;
        self.reader.get_ref().set_read_timeout(timeout)?;
        self.send(req)?;
        match self.recv()? {
            Some(v) => {
                if v.get("ok") == Some(&Value::Bool(false)) {
                    bail!("{}", v.get("error").and_then(|e| e.as_str()).unwrap_or("daemon error"));
                }
                Ok(v)
            }
            None => bail!("daemon closed the connection"),
        }
    }
}

/// Fire-and-forget: report an event. Returns the event id if delivered.
pub fn emit(ev: Event) -> Option<u64> {
    let mut bus = Bus::connect().ok()?;
    let reply = bus.call(&json!({"op": "emit", "event": ev}), Some(Duration::from_secs(2))).ok()?;
    reply.get("id").and_then(|v| v.as_u64())
}
