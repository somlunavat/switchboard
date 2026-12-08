//! Two-agent scenarios through the real binary: MCP over stdio, Claude Code
//! hooks and the human CLI, all sharing one auto-started daemon.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_switchboard");

/// A private state dir and daemon, stopped and removed on drop.
struct Env {
    home: PathBuf,
}

impl Env {
    fn new(name: &str) -> Self {
        let home = std::env::temp_dir().join(format!("sb-e2e-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        Self { home }
    }

    fn cmd(&self, agent: Option<&str>) -> Command {
        let mut c = Command::new(BIN);
        c.env("SWITCHBOARD_HOME", &self.home)
            .env_remove("SWITCHBOARD_AGENT")
            .env_remove("SWITCHBOARD_HEADLESS")
            .env_remove("SWITCHBOARD_NTFY_TOPIC")
            .env_remove("SWITCHBOARD_NTFY_URL");
        if let Some(a) = agent {
            c.env("SWITCHBOARD_AGENT", a);
        }
        c
    }

    /// Run the human CLI; panics on failure.
    fn cli(&self, args: &[&str]) -> String {
        let out = self.cmd(None).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// One MCP session as `agent`: handshake, then each (tool, args) call.
    /// Returns (is_error, parsed result text) per call.
    fn mcp(&self, agent: &str, calls: &[(&str, Value)]) -> Vec<(bool, Value)> {
        let mut input = String::new();
        let mut push = |v: Value| input.push_str(&format!("{v}\n"));
        push(json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}}));
        push(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        for (i, (tool, args)) in calls.iter().enumerate() {
            push(
                json!({"jsonrpc": "2.0", "id": i + 1, "method": "tools/call",
                "params": {"name": tool, "arguments": args}}),
            );
        }
        let out = self.pipe(self.cmd(Some(agent)).arg("mcp"), &input);
        let lines: Vec<Value> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), calls.len() + 1, "one reply per request");
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "switchboard");
        lines[1..]
            .iter()
            .map(|l| {
                let r = &l["result"];
                let text = r["content"][0]["text"].as_str().unwrap();
                let is_err = r["isError"].as_bool().unwrap_or(false);
                (
                    is_err,
                    serde_json::from_str(text).unwrap_or_else(|_| json!(text)),
                )
            })
            .collect()
    }

    fn hook(
        &self,
        agent: &str,
        event: &str,
        input: Value,
        extra: &[(&str, &str)],
    ) -> Option<Value> {
        let mut cmd = self.cmd(Some(agent));
        cmd.args(["hook", event]).envs(extra.iter().copied());
        let out = self.pipe(&mut cmd, &input.to_string());
        assert!(out.status.success());
        let stdout = String::from_utf8(out.stdout).unwrap();
        (!stdout.trim().is_empty()).then(|| serde_json::from_str(&stdout).unwrap())
    }

    fn pipe(&self, cmd: &mut Command, input: &str) -> Output {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.cmd(None).args(["daemon", "--stop"]).output();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn edit(file: &str) -> Value {
    json!({"session_id": "s", "cwd": "/repo", "hook_event_name": "PreToolUse",
        "tool_name": "Edit", "tool_input": {"file_path": file}})
}

#[test]
fn lease_conflict() {
    let env = Env::new("lease");
    let wt = [("SWITCHBOARD_WORKTREE", "/repo")];

    let r = env.mcp(
        "agent-1",
        &[("lease", json!({"resource": "path:src/store/**"}))],
    );
    assert!(!r[0].0, "{:?}", r[0].1);

    let r = env.mcp(
        "agent-2",
        &[("lease", json!({"resource": "path:src/store/db.rs"}))],
    );
    assert!(r[0].0);
    let msg = r[0].1.as_str().unwrap();
    assert!(msg.contains("held by `agent-1` until"), "{msg}");

    // The PreToolUse guard enforces it on agent-2's edits, not agent-1's.
    let deny = env
        .hook(
            "agent-2",
            "pre-tool-use",
            edit("/repo/src/store/db.rs"),
            &wt,
        )
        .unwrap();
    let out = &deny["hookSpecificOutput"];
    assert_eq!(out["permissionDecision"], "deny");
    assert!(
        out["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .contains("`agent-1`")
    );
    assert!(
        env.hook(
            "agent-1",
            "pre-tool-use",
            edit("/repo/src/store/db.rs"),
            &wt
        )
        .is_none()
    );
    assert!(
        env.hook("agent-2", "pre-tool-use", edit("/repo/README.md"), &wt)
            .is_none()
    );

    // Once released, agent-2 can lease and edit.
    env.mcp("agent-1", &[("release", json!({}))]);
    assert!(
        env.hook(
            "agent-2",
            "pre-tool-use",
            edit("/repo/src/store/db.rs"),
            &wt
        )
        .is_none()
    );
    let r = env.mcp(
        "agent-2",
        &[("lease", json!({"resource": "path:src/store/db.rs"}))],
    );
    assert!(!r[0].0);
}

#[test]
fn ack_flow() {
    let env = Env::new("ack");
    env.mcp("agent-1", &[("inbox", json!({}))]);
    env.mcp("agent-2", &[("inbox", json!({}))]);

    let r = env.mcp(
        "agent-1",
        &[("send", json!({"to": "agent-2", "subject": "schema changed", "body": "migrate first", "ack_required": true}))],
    );
    let id = r[0].1["id"].as_i64().unwrap();

    // SessionStart surfaces it; PostToolUse doesn't repeat it.
    let ctx = env
        .hook("agent-2", "session-start", json!({"session_id": "s2"}), &[])
        .unwrap();
    let text = ctx["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(text.contains("schema changed"), "{text}");
    assert!(
        env.hook("agent-2", "post-tool-use", json!({}), &[])
            .is_none()
    );

    let r = env.mcp(
        "agent-2",
        &[
            ("read", json!({"id": id})),
            ("inbox", json!({})),
            ("ack", json!({"id": id})),
            ("inbox", json!({})),
            ("reply", json!({"id": id, "body": "migrated"})),
        ],
    );
    assert_eq!(r[0].1["body"], "migrate first");
    assert_eq!(r[1].1[0]["id"], id, "read but unacked stays in the inbox");
    assert!(!r[2].0);
    assert_eq!(r[3].1, json!([]));
    assert_eq!(r[4].1["to"], "agent-1");

    // agent-1 hears about the reply on its next tool call.
    let notice = env
        .hook("agent-1", "post-tool-use", json!({}), &[])
        .unwrap();
    let text = notice["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(text.contains("Re: schema changed"), "{text}");
}

#[test]
fn stop_hook_waits_for_mail() {
    let env = Env::new("stop");
    env.mcp("agent-1", &[("inbox", json!({}))]);

    let waiter = {
        let mut cmd = env.cmd(Some("agent-1"));
        cmd.args(["hook", "stop"])
            .env("SWITCHBOARD_HEADLESS", "1")
            .env("SWITCHBOARD_STOP_WAIT", "20");
        thread::spawn(move || {
            let mut child = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(br#"{"session_id":"s1","stop_hook_active":false}"#)
                .unwrap();
            child.wait_with_output().unwrap()
        })
    };
    thread::sleep(Duration::from_millis(500));
    env.cli(&["mail", "send", "agent-1", "next step", "-m", "open the PR"]);

    let out = waiter.join().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["decision"], "block");
    assert!(v["reason"].as_str().unwrap().contains("open the PR"));

    // A continuation stop with no new mail lets the agent go idle.
    let none = env.hook(
        "agent-1",
        "stop",
        json!({"session_id": "s1", "stop_hook_active": true}),
        &[("SWITCHBOARD_HEADLESS", "1")],
    );
    assert!(none.is_none());
    assert!(env.cli(&["status"]).contains("idle"));
}

#[test]
fn done_notifies_the_human() {
    let env = Env::new("done");
    env.cli(&["task", "add", "ship parser"]);
    let r = env.mcp(
        "agent-1",
        &[
            ("tasks_ready", json!({})),
            ("claim", json!({"id": 1})),
            ("lease", json!({"resource": "port:3000"})),
            (
                "done",
                json!({"summary": "PR opened", "refs": {"pr": "https://example.invalid/1"}}),
            ),
        ],
    );
    assert_eq!(r[0].1[0]["title"], "ship parser");
    assert_eq!(r[3].1["released"], 1);
    let inbox = env.cli(&["mail"]);
    assert!(
        inbox.contains("Done: #1 ship parser") && inbox.contains("[done]"),
        "{inbox}"
    );
}

#[test]
fn stop_hook_survives_daemon_restart() {
    let env = Env::new("restart");
    env.mcp("agent-1", &[("inbox", json!({}))]);

    let mut cmd = env.cmd(Some("agent-1"));
    cmd.args(["hook", "stop"])
        .env("SWITCHBOARD_HEADLESS", "1")
        .env("SWITCHBOARD_STOP_WAIT", "30");
    let waiter = thread::spawn(move || {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"session_id":"s1","stop_hook_active":false}"#)
            .unwrap();
        child.wait_with_output().unwrap()
    });
    thread::sleep(Duration::from_millis(500));
    env.cli(&["daemon", "--stop"]);

    // The hook reconnects (restarting the daemon) and still records the
    // agent as idle, so mail can resume it later.
    let out = waiter.join().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("reconnecting"));
    assert!(env.cli(&["status"]).contains("idle"));
}

#[test]
fn watchdog_fails_crashed_agent() {
    let env = Env::new("watchdog");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
    // A harness that runs briefly and dies without its Stop hook.
    let fake = base.join("crashing-harness");
    std::fs::write(&fake, "#!/bin/sh\nsleep 2\n").unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    // This first command starts the daemon, which inherits the fast watchdog.
    let out = env
        .cmd(None)
        .current_dir(&repo)
        .env("SWITCHBOARD_CLAUDE_BIN", &fake)
        .env("SWITCHBOARD_WORKTREES", &worktrees)
        .env("SWITCHBOARD_WATCHDOG_SECS", "1")
        .args(["spawn", "crashy task"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    env.mcp("agent-1", &[("lease", json!({"resource": "path:src/**"}))]);
    assert!(env.cli(&["status"]).contains("agent-1      active"));

    let mut status = String::new();
    for _ in 0..40 {
        thread::sleep(Duration::from_millis(250));
        status = env.cli(&["status"]);
        if status.contains("agent-1      failed") {
            break;
        }
    }
    assert!(status.contains("agent-1      failed"), "{status}");
    assert!(env.cli(&["lease"]).contains("no active leases"));
    assert!(
        env.cli(&["task", "list"])
            .contains("open -            crashy task")
    );
    let mail = env.cli(&["mail"]);
    assert!(
        mail.contains("[failed] agent-1 stopped unexpectedly"),
        "{mail}"
    );

    let _ = std::fs::remove_dir_all(&base);
}
