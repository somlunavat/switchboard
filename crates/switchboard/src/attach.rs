//! `switchboard attach`: take over a headless agent's session in a terminal,
//! and hand it back when done.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::{Value, json};
use switchboard_core::model::Agent;

use crate::harness;

/// Where the session opens: tmux, a macOS Terminal window, or nowhere (the
/// command is returned for the human to run). `SWITCHBOARD_TERMINAL`
/// (`tmux`, `terminal` or `print`) overrides the choice.
pub fn attach(
    home: &Path,
    name: &str,
    mut call: impl FnMut(&str, Value) -> Result<Value>,
) -> Result<Opened> {
    let agent: Agent = serde_json::from_value(call("agent_show", json!({ "name": name }))?)?;
    // Build the command before stopping anything, so a failure leaves the
    // agent running as it was.
    let line = harness::attach_command(home, &agent)?;
    let pid: Option<i64> = serde_json::from_value(call("agent_attach", json!({ "name": name }))?)?;
    if let Some(pid) = pid {
        stop(pid);
    }
    open(&line, name)
}

#[derive(Debug)]
pub enum Opened {
    Tmux,
    Terminal,
    /// No terminal to open: the human runs this.
    Print(String),
}

impl std::fmt::Display for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tmux => write!(
                f,
                "opened in a new tmux window; quit claude there to hand it back"
            ),
            Self::Terminal => write!(
                f,
                "opened in a new Terminal window; quit claude there to hand it back"
            ),
            Self::Print(line) => write!(
                f,
                "run this in a terminal; quitting claude hands it back:\n\n{line}"
            ),
        }
    }
}

/// Stop a headless run, its process group included, and wait for it, so
/// two processes never write the same session.
fn stop(pid: i64) {
    let signal = |sig: &str| {
        let _ = Command::new("kill")
            .args([sig, "--", &format!("-{pid}")])
            .stderr(Stdio::null())
            .status();
    };
    signal("-TERM");
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    if alive(pid) {
        signal("-KILL");
    }
}

fn alive(pid: i64) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn open(line: &str, name: &str) -> Result<Opened> {
    let choice = std::env::var("SWITCHBOARD_TERMINAL").unwrap_or_else(|_| {
        if std::env::var_os("TMUX").is_some() {
            "tmux".into()
        } else if cfg!(target_os = "macos") {
            "terminal".into()
        } else {
            "print".into()
        }
    });
    match choice.as_str() {
        "tmux" => {
            let ok = Command::new("tmux")
                .args(["new-window", "-n", name, line])
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                bail!("could not open a tmux window; run it yourself:\n{line}");
            }
            Ok(Opened::Tmux)
        }
        "terminal" => {
            let script = line.replace('\\', "\\\\").replace('"', "\\\"");
            let ok = Command::new("osascript")
                .args([
                    "-e",
                    "tell application \"Terminal\"",
                    "-e",
                    "activate",
                    "-e",
                    &format!("do script \"{script}\""),
                    "-e",
                    "end tell",
                ])
                .stdout(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                bail!("could not open Terminal; run it yourself:\n{line}");
            }
            Ok(Opened::Terminal)
        }
        _ => Ok(Opened::Print(line.to_owned())),
    }
}
