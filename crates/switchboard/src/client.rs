//! Talks to the daemon over its Unix socket, starting it if needed.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde_json::Value;
use switchboard_core::api::{Request, Response};

use crate::paths;

/// The daemon handled the request and refused it, as opposed to the
/// connection failing.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    agent: String,
}

impl Client {
    /// Connect as `agent`, starting the daemon on demand.
    pub fn connect(home: &Path, agent: &str) -> Result<Self> {
        Self::from_stream(connect_or_start(home)?, agent)
    }

    /// Connect as `agent` only if the daemon is already running.
    pub fn attach(home: &Path, agent: &str) -> Result<Self> {
        let stream = UnixStream::connect(paths::socket(home))
            .context("the switchboard daemon is not running")?;
        Self::from_stream(stream, agent)
    }

    fn from_stream(stream: UnixStream, agent: &str) -> Result<Self> {
        Ok(Self {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            agent: agent.to_owned(),
        })
    }

    pub fn call(&mut self, op: &str, args: Value) -> Result<Value> {
        let req = Request {
            agent: self.agent.clone(),
            op: op.to_owned(),
            args,
        };
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .context("lost connection to the switchboard daemon")?;
        let mut buf = String::new();
        if self.reader.read_line(&mut buf)? == 0 {
            bail!("the switchboard daemon closed the connection");
        }
        let resp: Response = serde_json::from_str(&buf)?;
        if resp.ok {
            Ok(resp.result)
        } else {
            Err(Refused(resp.error.unwrap_or_else(|| "unknown error".into())).into())
        }
    }

    /// `call`, decoding the result into `T`.
    pub fn get<T: DeserializeOwned>(&mut self, op: &str, args: Value) -> Result<T> {
        Ok(serde_json::from_value(self.call(op, args)?)?)
    }
}

fn connect_or_start(home: &Path) -> Result<UnixStream> {
    let sock = paths::socket(home);
    if let Ok(s) = UnixStream::connect(&sock) {
        return Ok(s);
    }
    start_daemon(home)?;
    for attempt in 0..60u64 {
        sleep(Duration::from_millis(10 + attempt * 5));
        if let Ok(s) = UnixStream::connect(&sock) {
            return Ok(s);
        }
    }
    bail!(
        "could not reach the switchboard daemon at {}; see {}",
        sock.display(),
        home.join("switchboard.log").display()
    )
}

/// Start `switchboard daemon` detached. Concurrent starts are safe: the daemon
/// takes a file lock and extra instances exit.
fn start_daemon(home: &Path) -> Result<()> {
    fs::create_dir_all(home)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("switchboard.log"))?;
    Command::new(std::env::current_exe()?)
        .arg("daemon")
        .env("SWITCHBOARD_HOME", home)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .context("failed to start the switchboard daemon")?;
    Ok(())
}
