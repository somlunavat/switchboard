//! Pushes human-facing mail (`needs_decision`, `blocked`, `failed`, `done`)
//! to ntfy. Uses `curl` so the binary carries no TLS stack.
//!
//! Configure with `SWITCHBOARD_NTFY_TOPIC` (a topic on ntfy.sh) or
//! `SWITCHBOARD_NTFY_URL` (a full topic URL on any server), plus an optional
//! `SWITCHBOARD_NTFY_TOKEN`.

use std::env;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread;

use switchboard_core::model::{Kind, Message};

const MAX_PUSH_CHARS: usize = 3_000;

pub fn start() -> Option<Sender<Message>> {
    let url = topic_url()?;
    let token = env::var("SWITCHBOARD_NTFY_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    eprintln!("switchboard: pushing notifications to {url}");
    let (tx, rx) = mpsc::channel::<Message>();
    thread::spawn(move || {
        for msg in rx {
            if let Err(e) = push(&url, token.as_deref(), &msg) {
                eprintln!("switchboard: ntfy push for message #{} failed: {e}", msg.id);
            }
        }
    });
    Some(tx)
}

fn topic_url() -> Option<String> {
    let nonempty = |k| env::var(k).ok().filter(|v: &String| !v.is_empty());
    nonempty("SWITCHBOARD_NTFY_URL")
        .or_else(|| nonempty("SWITCHBOARD_NTFY_TOPIC").map(|t| format!("https://ntfy.sh/{t}")))
}

fn push(url: &str, token: Option<&str>, msg: &Message) -> std::io::Result<()> {
    let header = |s: &str| s.replace(['\r', '\n'], " ");
    let priority = match msg.kind {
        Kind::NeedsDecision | Kind::Blocked | Kind::Failed => "high",
        _ => "default",
    };
    let mut body: String = msg.body.chars().take(MAX_PUSH_CHARS).collect();
    if body.is_empty() {
        body.clone_from(&msg.subject);
    }
    body.push_str(&format!(
        "\n\nswitchboard mail read {} · switchboard mail reply {} -m \"...\"",
        msg.id, msg.id
    ));

    let mut cmd = Command::new("curl");
    cmd.args(["-fsS", "-m", "10", "-o", "/dev/null"])
        .args([
            "-H",
            &format!("Title: {}: {}", msg.from_agent, header(&msg.subject)),
        ])
        .args(["-H", &format!("Priority: {priority}")])
        .args(["-H", &format!("Tags: {}", msg.kind)])
        .args(["--data-binary", "@-", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    if let Some(t) = token {
        cmd.args(["-H", &format!("Authorization: Bearer {t}")]);
    }
    let mut child = cmd.spawn()?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(body.as_bytes())?;
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("curl exited with {status}")))
    }
}
