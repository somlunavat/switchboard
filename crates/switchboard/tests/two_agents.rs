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
const GIT_IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "t"),
    ("GIT_AUTHOR_EMAIL", "t@t"),
    ("GIT_COMMITTER_NAME", "t"),
    ("GIT_COMMITTER_EMAIL", "t@t"),
];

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
            .env("SWITCHBOARD_PLAN", "api")
            .env("SWITCHBOARD_WAKE_DELAY_SECS", "0")
            .env("SWITCHBOARD_START_STAGGER_SECS", "0")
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
fn edits_lock_files_without_asking() {
    let env = Env::new("autolock");
    let wt = [("SWITCHBOARD_WORKTREE", "/repo")];
    // agent-1 just edits; the hook locks the file for it.
    assert!(
        env.hook("agent-1", "pre-tool-use", edit("/repo/src/lib.rs"), &wt)
            .is_none()
    );
    assert!(env.cli(&["lock"]).contains("path:src/lib.rs"));
    let deny = env
        .hook("agent-2", "pre-tool-use", edit("/repo/src/lib.rs"), &wt)
        .unwrap();
    assert_eq!(deny["hookSpecificOutput"]["permissionDecision"], "deny");
    // Shared files stay open to everyone.
    assert!(
        env.hook("agent-1", "pre-tool-use", edit("/repo/Cargo.lock"), &wt)
            .is_none()
    );
    assert!(
        env.hook("agent-2", "pre-tool-use", edit("/repo/Cargo.lock"), &wt)
            .is_none()
    );
    assert!(!env.cli(&["lock"]).contains("Cargo.lock"));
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
    // The agent knows its task: `done` echoes only the id.
    assert_eq!(r[3].1["task"], 1, "{}", r[3].1);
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
    assert!(env.cli(&["lock"]).contains("no locks held"));
    // The old name still works.
    assert!(env.cli(&["lease"]).contains("no locks held"));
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

#[test]
fn reap_removes_merged_agents_only() {
    let env = Env::new("reap");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let fake = base.join("quick-harness");
    std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    // agent-1's work is merged, agent-2's is not, agent-3 left a change.
    for task in ["merged work", "unmerged work", "dirty work"] {
        run(&["spawn", task]);
    }
    for (n, file) in [(1, "a.txt"), (2, "b.txt")] {
        let wt = worktrees.join(format!("agent-{n}"));
        std::fs::write(wt.join(file), "x").unwrap();
        std::fs::create_dir_all(wt.join("__pycache__")).unwrap();
        std::fs::write(wt.join("__pycache__/m.pyc"), "x").unwrap();
        git(&wt, &["add", file]);
        git(&wt, &["commit", "-q", "-m", file]);
    }
    std::fs::write(worktrees.join("agent-3/c.txt"), "x").unwrap();
    git(&repo, &["merge", "-q", "--ff-only", "switchboard/agent-1"]);
    // Agents still working are never touched.
    let kept = run(&["clean", "agent-3"]);
    assert!(kept.contains("kept   agent-3: still active"), "{kept}");
    for (n, task) in [(1, 1), (2, 2), (3, 3)] {
        let r = env.mcp(&format!("agent-{n}"), &[("done", json!({"task_id": task}))]);
        assert!(!r[0].0, "{:?}", r[0].1);
    }

    let dry = run(&["clean", "--dry-run"]);
    assert!(dry.contains("would clean up agent-1 (merged)"), "{dry}");
    assert!(
        worktrees.join("agent-1").exists(),
        "dry run changes nothing"
    );

    let out = run(&["reap"]);
    assert!(
        out.contains("cleaned up agent-1 (merged): worktree removed, branch deleted"),
        "{out}"
    );
    assert!(
        out.contains("kept   agent-2: switchboard/agent-2 is not merged into main"),
        "{out}"
    );
    assert!(
        out.contains("kept   agent-3: uncommitted changes in c.txt"),
        "{out}"
    );
    assert!(!worktrees.join("agent-1").exists());
    assert!(env.home.join("logs/archive/agent-1.log").exists());
    let status = env.cli(&["status"]);
    let agents = status.split("\ntasks").next().unwrap();
    assert!(
        !agents.contains("agent-1") && agents.contains("agent-2"),
        "{status}"
    );

    // --force reaps, but never deletes an unmerged branch.
    let out = run(&["clean", "agent-2", "--force"]);
    assert!(
        out.contains("cleaned up agent-2 (forced): worktree removed, unmerged branch kept"),
        "{out}"
    );
    git(
        &repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/heads/switchboard/agent-2",
        ],
    );
    assert!(run(&["reap", "agent-2"]).contains("agent-2: not found (or already cleaned up)"));
    let _ = std::fs::remove_dir_all(&base);
}

/// Agents pay for every byte of a tool result on every turn. These budgets
/// hold a typical load (5 messages, 5 tasks, 2 leases) to the shaped sizes.
#[test]
fn agent_payloads_stay_within_budget() {
    let env = Env::new("budget");
    env.mcp("a1", &[("inbox", json!({}))]);
    for i in 0..5 {
        env.cli(&[
            "task",
            "add",
            &format!("Implement feature number {i} in the parser module"),
        ]);
    }
    let body = "Should we use WAL mode or rollback journal for the cache database? ".repeat(2);
    let sends: Vec<(&str, Value)> = (0..5)
        .map(|i| {
            (
                "send",
                json!({"to": "a1", "subject": format!("Question {i} about the cache layer"),
                            "body": body, "kind": "question"}),
            )
        })
        .collect();
    env.mcp("a2", &sends);
    env.mcp(
        "a1",
        &[
            ("claim", json!({"id": 1})),
            ("lease", json!({"resource": "path:src/**"})),
            ("lease", json!({"resource": "path:docs/**"})),
        ],
    );

    let r = env.mcp("a1", &[("inbox", json!({})), ("tasks_ready", json!({}))]);
    let (inbox, ready) = (r[0].1.to_string(), r[1].1.to_string());
    assert!(
        !inbox.contains("created_at") && !inbox.contains("\"read\""),
        "{inbox}"
    );
    assert!(
        inbox.len() <= 1250,
        "inbox is {} bytes: {inbox}",
        inbox.len()
    );
    assert!(
        ready.len() <= 450,
        "tasks_ready is {} bytes: {ready}",
        ready.len()
    );

    let start = env
        .hook("a1", "session-start", json!({"session_id": "s1"}), &[])
        .unwrap()
        .to_string();
    assert!(start.contains("2 more, see `inbox`"), "{start}");
    assert!(
        start.len() <= 620,
        "session_start is {} bytes: {start}",
        start.len()
    );
}

#[test]
fn printing_into_a_closed_pipe_exits_quietly() {
    let env = Env::new("sigpipe");
    env.cli(&["task", "add", "something"]);
    // A pipe whose reader is already gone, like `switchboard status | true`.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = env
        .cmd(None)
        .arg("status")
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&out.status),
        Some(13),
        "killed by SIGPIPE, like other Unix tools"
    );
}

#[test]
fn init_configures_and_spawn_runs_setup() {
    let env = Env::new("init");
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
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("Cargo.toml"), "").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    // A stand-in Claude Code that is installed, logged in and exits at once.
    let fake = base.join("claude");
    std::fs::write(
        &fake,
        "#!/bin/sh\ncase \"$1\" in --version) echo '9.9 (Claude Code)';; --help) echo '  --exclude-dynamic-system-prompt-sections';; auth) echo '{\"loggedIn\":true,\"authMethod\":\"test\"}';; esac\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        env.cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .args(args)
            .output()
            .unwrap()
    };

    let out = run(&["init"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("test:  cargo test") && stdout.contains("Ready."),
        "{stdout}"
    );
    let config = std::fs::read_to_string(repo.join(".switchboard.toml")).unwrap();
    assert!(
        config.contains("base = \"main\"") && config.contains("test = \"cargo test\""),
        "{config}"
    );

    // Setup runs in the new worktree before the agent starts.
    std::fs::write(
        repo.join(".switchboard.toml"),
        config.replace("# setup = \"npm ci\"", "setup = \"touch setup-ran\""),
    )
    .unwrap();
    let out = run(&["spawn", "first"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("setup:    touch setup-ran"));
    assert!(worktrees.join("agent-1/setup-ran").exists());

    // A failing setup leaves no worktree or branch, and the task stays open.
    std::fs::write(repo.join(".switchboard.toml"), "setup = \"exit 3\"\n").unwrap();
    let out = run(&["spawn", "second"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("setup `exit 3` failed"));
    assert!(!worktrees.join("agent-2").exists());
    assert!(env.cli(&["task", "list", "--ready"]).contains("second"));

    // doctor reports a broken config with the fix.
    std::fs::write(repo.join(".switchboard.toml"), "max_agent = 2\n").unwrap();
    let out = run(&["doctor"]);
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("unknown field `max_agent`"), "{stdout}");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn plugin_joins_only_initialized_repos_once() {
    let env = Env::new("plugin");
    let base = env.home.with_extension("repo");
    let repo = base.join("repo");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    let hook = |dir: &std::path::Path, extra: &[(&str, &str)]| {
        let mut c = env.cmd(None);
        c.current_dir(dir)
            .env_remove("SWITCHBOARD_WORKTREE")
            .args(["hook", "session-start", "--plugin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        for (k, v) in extra {
            c.env(k, v);
        }
        let mut child = c.spawn().unwrap();
        child.stdin.take().unwrap().write_all(b"{}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let tools = |dir: &std::path::Path, home: bool| {
        let mut c = Command::new(BIN);
        c.current_dir(dir)
            .env_remove("SWITCHBOARD_AGENT")
            .env_remove("SWITCHBOARD_WORKTREE")
            .args(["mcp", "--plugin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if home {
            c.env("SWITCHBOARD_HOME", &env.home);
        } else {
            c.env_remove("SWITCHBOARD_HOME");
        }
        let mut child = c.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
        reply["result"]["tools"].as_array().unwrap().len()
    };

    // Not initialized: the plugin stays out entirely.
    assert_eq!(hook(&repo, &[]), "");
    assert_eq!(tools(&repo, true), 0);
    // Outside any git repository the server still starts, with no tools.
    assert_eq!(tools(&base, false), 0);

    std::fs::write(repo.join(".switchboard.toml"), "").unwrap();
    let out = hook(&repo, &[]);
    assert!(out.contains("You are `lead`, the human's session"), "{out}");
    assert!(
        !out.contains("claim"),
        "the lead is not told to claim tasks: {out}"
    );
    assert!(tools(&repo, true) > 0);
    assert!(hook(&repo, &[("SWITCHBOARD_AGENT", "reviewer")]).contains("You are `reviewer`"));

    // Spawned agents and install-hooks projects already have hooks.
    assert_eq!(hook(&repo, &[("SWITCHBOARD_WORKTREE", "/elsewhere")]), "");
    env.cli(&["install-hooks", repo.to_str().unwrap()]);
    assert_eq!(hook(&repo, &[]), "");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn daemon_reports_conflicts_once() {
    let env = Env::new("conflicts");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("lib.rs"), "fn a() {}\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let fake = base.join("claude");
    std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_CONFLICT_SECS", "1")
            // The stand-in exits at once; keep its agents active.
            .env("SWITCHBOARD_WATCHDOG_SECS", "3600")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["spawn", "rename a"]);
    run(&["spawn", "rename a differently"]);
    for (n, body) in [("agent-1", "fn b() {}\n"), ("agent-2", "fn c() {}\n")] {
        let wt = worktrees.join(n);
        std::fs::write(wt.join("lib.rs"), body).unwrap();
        git(&wt, &["commit", "-qam", "rename"]);
    }
    // Listing the inbox marks it read, so a repeat report would show as new mail.
    let mut inbox = String::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while inbox.is_empty() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(200));
        inbox = run(&["mail"]).replace("inbox empty", "").trim().to_owned();
    }
    assert!(
        inbox.contains("agent-1 and agent-2 will conflict"),
        "{inbox}"
    );
    assert!(inbox.contains("`lib.rs`"), "{inbox}");
    // Later scans find the same conflict and stay quiet.
    thread::sleep(Duration::from_millis(2500));
    assert!(run(&["mail"]).contains("inbox empty"));
    let r = env.mcp("agent-2", &[("inbox", json!({}))]);
    assert!(
        r[0].1.to_string().contains("overlaps with agent-1"),
        "{}",
        r[0].1
    );
    run(&["daemon", "--stop"]);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn attach_takes_over_and_detach_hands_back() {
    let env = Env::new("attach");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "init"],
    ] {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }
    // A stand-in headless agent: records its session through the real
    // hook and its pid, then keeps running like an agent at work.
    let fake = base.join("claude");
    let pid_file = base.join("agent.pid");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho $$ > {}\necho '{{\"session_id\":\"sess-9\"}}' | {BIN} hook session-start >/dev/null\nexec sleep 30\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        env.cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_TERMINAL", "print")
            .args(args)
            .output()
            .unwrap()
    };
    let text = |o: &Output| String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(run(&["spawn", "work"]).status.success());

    // Attach as soon as the agent has a session to attach to.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let out = loop {
        let out = run(&["attach", "agent-1"]);
        if out.status.success() || std::time::Instant::now() > deadline {
            break out;
        }
        thread::sleep(Duration::from_millis(100));
    };
    let stdout = text(&out);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("--resume sess-9"), "{stdout}");
    assert!(stdout.contains("SWITCHBOARD_AGENT=agent-1"), "{stdout}");
    assert!(stdout.contains("detach agent-1"), "{stdout}");
    // The headless run was stopped, and that is not taken for a crash.
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let alive = Command::new("kill")
        .args(["-0", pid.trim()])
        .status()
        .unwrap()
        .success();
    assert!(!alive, "headless process {pid} still running");
    let status = text(&run(&["status"]));
    assert!(
        status
            .lines()
            .any(|l| l.contains("agent-1") && l.contains("active")),
        "{status}"
    );

    assert!(run(&["detach", "agent-1"]).status.success());
    let status = text(&run(&["status"]));
    assert!(
        status
            .lines()
            .any(|l| l.contains("agent-1") && l.contains("idle")),
        "{status}"
    );
    run(&["daemon", "--stop"]);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn agents_over_budget_are_not_resumed() {
    let env = Env::new("over-budget");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join(".switchboard.toml"),
        "[budget]\nper_agent_usd = 1.0\n",
    )
    .unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."],
        &["commit", "-q", "-m", "init"],
    ] {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }
    // A stand-in agent: one $1.50 run, then it stops like a headless agent.
    let fake = base.join("claude");
    let runs = base.join("runs");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho run >> {runs}\necho '{{\"session_id\":\"s1\"}}' | {BIN} hook session-start >/dev/null\n\
             echo '{{\"type\":\"result\",\"subtype\":\"success\",\"num_turns\":3,\"total_cost_usd\":1.5}}'\n\
             echo '{{}}' | {BIN} hook stop >/dev/null\n",
            runs = runs.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["spawn", "expensive work"]);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut inbox = String::new();
    while !inbox.contains("budget") && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
        inbox.push_str(&run(&["mail"]));
    }
    assert!(
        inbox.contains("agent-1 reached its $1.00 budget"),
        "{inbox}"
    );
    let status = run(&["status"]);
    assert!(
        status
            .lines()
            .any(|l| l.contains("agent-1") && l.contains("idle") && l.contains("$1.50")),
        "{status}"
    );
    // Mail no longer resumes it, and the notice is not repeated.
    run(&["mail", "send", "agent-1", "one more thing"]);
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().count(), 1);
    assert!(run(&["mail"]).contains("inbox empty"));
    run(&["daemon", "--stop"]);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn agents_over_token_budget_are_not_resumed() {
    let env = Env::new("over-token-budget");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join(".switchboard.toml"),
        "[budget]\nper_agent_tokens = 20000\n",
    )
    .unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."],
        &["commit", "-q", "-m", "init"],
    ] {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }
    // A stand-in agent: one $1.50 run, then it stops like a headless agent.
    let fake = base.join("claude");
    let runs = base.join("runs");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho run >> {runs}\necho '{{\"session_id\":\"s1\"}}' | {BIN} hook session-start >/dev/null\n\
             echo '{{\"type\":\"result\",\"subtype\":\"success\",\"num_turns\":3,\"total_cost_usd\":0.01,\"usage\":{{\"input_tokens\":5,\"output_tokens\":300,\"cache_read_input_tokens\":30000}}}}'\n\
             echo '{{}}' | {BIN} hook stop >/dev/null\n",
            runs = runs.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["spawn", "expensive work"]);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut inbox = String::new();
    while !inbox.contains("budget") && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
        inbox.push_str(&run(&["mail"]));
    }
    assert!(
        inbox.contains("agent-1 reached its 20k token budget"),
        "{inbox}"
    );
    let status = run(&["status"]);
    assert!(
        status
            .lines()
            .any(|l| l.contains("agent-1") && l.contains("idle") && l.contains("30k tok")),
        "{status}"
    );
    // Mail no longer resumes it, and the notice is not repeated.
    run(&["mail", "send", "agent-1", "one more thing"]);
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().count(), 1);
    assert!(run(&["mail"]).contains("inbox empty"));
    run(&["daemon", "--stop"]);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn land_rebases_tests_and_fast_forwards() {
    let env = Env::new("land");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("shared.txt"), "one\n").unwrap();
    std::fs::write(repo.join("check.sh"), "! grep -q BAD *.txt\n").unwrap();
    std::fs::write(repo.join(".switchboard.toml"), "test = \"sh check.sh\"\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let fake = base.join("claude");
    std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_WATCHDOG_SECS", "3600")
            // land commits (rebases); CI runners have no git identity.
            .envs(GIT_IDENTITY)
            .env("SWITCHBOARD_CONFLICT_SECS", "0")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    // Four agents finish: two clean, one whose work fails the tests, and
    // one that changes the same line as the first.
    let work: [(&str, &str, &str); 4] = [
        ("add a", "a.txt", "a\n"),
        ("add b", "b.txt", "b\n"),
        ("add c", "c.txt", "BAD\n"),
        ("edit shared", "shared.txt", "uno\n"),
    ];
    for (i, (title, file, body)) in work.iter().enumerate() {
        run(&["spawn", title]);
        let name = format!("agent-{}", i + 1);
        let wt = worktrees.join(&name);
        std::fs::write(wt.join(file), body).unwrap();
        if i == 0 {
            std::fs::write(wt.join("shared.txt"), "ONE\n").unwrap();
        }
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "-q", "-m", title]);
        env.mcp(&name, &[("done", json!({"summary": "finished"}))]);
    }

    let plan = run(&["land", "--dry-run"]);
    let order: Vec<&str> = plan
        .lines()
        .filter_map(|l| l.split_whitespace().nth(2))
        .collect();
    assert_eq!(
        order,
        ["agent-1", "agent-2", "agent-3", "agent-4"],
        "{plan}"
    );
    assert_eq!(
        git(&repo, &["rev-list", "--count", "main"]).trim(),
        "1",
        "dry run changed main"
    );

    let out = run(&["land"]);
    assert!(out.contains("landed   agent-1"), "{out}");
    assert!(out.contains("landed   agent-2"), "{out}");
    assert!(
        out.contains("returned agent-3") && out.contains("fails after rebasing"),
        "{out}"
    );
    assert!(
        out.contains("returned agent-4") && out.contains("conflicts"),
        "{out}"
    );
    // main moved, checkout included, with exactly the good work.
    assert!(repo.join("a.txt").exists() && repo.join("b.txt").exists());
    assert!(!repo.join("c.txt").exists());
    assert_eq!(
        std::fs::read_to_string(repo.join("shared.txt")).unwrap(),
        "ONE\n"
    );
    // The returned agents were told why, and their branches left as they were.
    let r = env.mcp("agent-4", &[("inbox", json!({}))]);
    assert!(r[0].1.to_string().contains("shared.txt"), "{}", r[0].1);
    assert_eq!(
        git(&worktrees.join("agent-4"), &["status", "--porcelain"]),
        ""
    );
    // Landing again finds nothing new from the landed agents.
    let again = run(&["land", "agent-1"]);
    assert!(again.contains("nothing beyond main"), "{again}");
    run(&["daemon", "--stop"]);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn land_with_a_remote_pushes_for_the_pull_request() {
    let env = Env::new("land-remote");
    let base = env.home.with_extension("repo");
    let (repo, origin, worktrees) = (
        base.join("repo"),
        base.join("origin.git"),
        base.join("worktrees"),
    );
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    git(
        &base,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "origin", "main"]);
    let fake = base.join("claude");
    std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_WATCHDOG_SECS", "3600")
            // land commits (rebases); CI runners have no git identity.
            .envs(GIT_IDENTITY)
            .env("SWITCHBOARD_CONFLICT_SECS", "0")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["spawn", "add a"]);
    let wt = worktrees.join("agent-1");
    std::fs::write(wt.join("a.txt"), "a\n").unwrap();
    git(&wt, &["add", "."]);
    git(&wt, &["commit", "-q", "-m", "add a"]);
    env.mcp("agent-1", &[("done", json!({"summary": "finished"}))]);
    // Someone else lands on origin meanwhile: the agent's branch must be
    // rebased onto it.
    let other = base.join("other");
    git(
        &base,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    std::fs::write(other.join("z.txt"), "z\n").unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "-q", "-m", "upstream"]);
    git(&other, &["push", "-q", "origin", "main"]);

    let out = run(&["land"]);
    assert!(
        out.contains("landed   agent-1") && out.contains("pushed; merge with --merge"),
        "{out}"
    );
    // The pushed branch sits on top of origin's main; main itself is untouched.
    let pushed = git(&origin, &["log", "--format=%s", "switchboard/agent-1"]);
    assert_eq!(
        pushed.lines().collect::<Vec<_>>(),
        ["add a", "upstream", "init"],
        "{pushed}"
    );
    assert_eq!(
        git(&origin, &["log", "--format=%s", "main"])
            .lines()
            .count(),
        2
    );
    run(&["daemon", "--stop"]);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn plan_queues_tasks_and_the_scheduler_respects_limits() {
    let env = Env::new("plan");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join(".switchboard.toml"), "max_agents = 2\n").unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."],
        &["commit", "-q", "-m", "init"],
    ] {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }
    // The planner answers with structured output; as an agent it just exits.
    let plan = json!({"type": "result", "subtype": "success", "is_error": false,
        "total_cost_usd": 0.02, "structured_output": {"tasks": [
            {"key": "a", "title": "Build A", "body": "A body", "depends_on": []},
            {"key": "c", "title": "Build C on A", "body": "", "depends_on": ["a"]},
            {"key": "b", "title": "Build B", "body": "", "depends_on": []}]}});
    let fake = base.join("claude");
    std::fs::write(
        &fake,
        format!("#!/bin/sh\ncase \"$*\" in *--json-schema*) echo '{plan}';; esac\nexit 0\n"),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_WATCHDOG_SECS", "3600")
            .env("SWITCHBOARD_CONFLICT_SECS", "0")
            .env("SWITCHBOARD_SCHEDULE_SECS", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let wait_for = |what: &dyn Fn(&str) -> bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            let status = run(&["status"]);
            if what(&status) || std::time::Instant::now() > deadline {
                return status;
            }
            thread::sleep(Duration::from_millis(200));
        }
    };
    // Rows of the agents section (events mention branches too).
    let agents = |s: &str| {
        s.lines()
            .filter(|l| l.starts_with("  agent-") && l.contains(" seen "))
            .count()
    };

    // Without --yes and without a terminal, nothing is queued.
    let out = run(&["plan", "build it"]);
    assert!(
        out.contains("1. Build A") && out.contains("2. Build C on A  (after 1)"),
        "{out}"
    );
    assert!(out.contains("rerun with --yes"));
    assert!(run(&["task", "list"]).contains("no tasks"));

    let out = run(&["plan", "build it", "--yes"]);
    assert!(out.contains("queued #1–#3"), "{out}");
    // A and B start; C waits for A even though a slot is free after A.
    let status = wait_for(&|s| agents(s) == 2);
    assert_eq!(agents(&status), 2, "{status}");
    thread::sleep(Duration::from_millis(2500));
    assert_eq!(
        agents(&run(&["status"])),
        2,
        "max_agents is 2 and C is not ready"
    );
    let tasks = run(&["task", "list", "--all"]);
    let a = tasks.lines().find(|l| l.contains("Build A")).unwrap();
    let a_agent = a
        .split_whitespace()
        .find(|w| w.starts_with("agent-"))
        .unwrap()
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
    let r = env.mcp(a_agent, &[("done", json!({"summary": "built A"}))]);
    assert!(!r[0].0, "{a_agent} done: {}", r[0].1);
    let status = wait_for(&|s| agents(s) == 3);
    assert_eq!(agents(&status), 3, "C starts once A is done: {status}");
    run(&["daemon", "--stop"]);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn usage_limit_pauses_agents_and_resumes_them_after_reset() {
    let env = Env::new("usage-limit");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "init"],
    ] {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }
    // A stand-in agent. Its first run is refused by the usage limit, which
    // resets in a few seconds, and the process exits. Later runs (resumes)
    // record their arguments and stop normally.
    let fake = base.join("claude");
    let runs = base.join("runs");
    std::fs::write(
        &fake,
        format!(
            r#"#!/bin/sh
echo '{{"session_id":"s1"}}' | {BIN} hook session-start >/dev/null
if [ ! -f {runs} ]; then
  echo first > {runs}
  echo "{{\"type\":\"rate_limit_event\",\"rate_limit_info\":{{\"status\":\"rejected\",\"resetsAt\":$(( $(date +%s) + 6 ))}}}}"
  echo '{{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":1,"total_cost_usd":0}}'
  exit 1
fi
echo "resumed $*" >> {runs}
echo '{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed"}}}}'
echo '{{}}' | {BIN} hook stop >/dev/null
"#,
            runs = runs.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_WATCHDOG_SECS", "1")
            .env("SWITCHBOARD_SCHEDULE_SECS", "1")
            .env("SWITCHBOARD_CONFLICT_SECS", "0")
            .env("SWITCHBOARD_STOP_WAIT", "0")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let wait_for = |what: &str, cond: &dyn Fn() -> bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !cond() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting: {what}"
            );
            thread::sleep(Duration::from_millis(200));
        }
    };
    run(&["spawn", "long job"]);
    wait_for("the pause", &|| {
        run(&["status"]).contains("agent-1      paused")
    });
    let status = run(&["status"]);
    assert!(status.contains("usage limit reached; resumes"), "{status}");
    assert!(
        status.contains("claimed agent-1"),
        "it keeps its task: {status}"
    );
    let mail = run(&["mail"]);
    assert!(
        mail.contains("usage limit reached: agents paused until"),
        "{mail}"
    );
    assert!(!mail.contains("stopped unexpectedly"), "{mail}");

    // Nothing new starts while the limit is in force, and mail waits.
    run(&["task", "add", "next job", "--queue"]);
    run(&["mail", "send", "agent-1", "a question"]);
    thread::sleep(Duration::from_secs(2));
    assert!(!run(&["status"]).contains("agent-2"));
    assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().count(), 1);

    // After the reset: agent-1 resumes, told to continue, and the queue moves.
    wait_for("the resume", &|| {
        std::fs::read_to_string(&runs).unwrap().contains("resumed")
    });
    // agent-1 resumes before the queued task gets an agent.
    let runs_now = std::fs::read_to_string(&runs).unwrap();
    let resumed = runs_now.split("resumed").nth(1).unwrap();
    assert!(
        resumed.contains("\"SWITCHBOARD_AGENT\":\"agent-1\"")
            && resumed.contains("usage limit has reset"),
        "{runs_now}"
    );
    wait_for("the queue", &|| run(&["status"]).contains("agent-2"));
    run(&["daemon", "--stop"]);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn idle_agents_wake_for_mail_that_needs_them_in_one_run() {
    let env = Env::new("wake-batch");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "init"],
    ] {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }
    // A stand-in agent that records each run's arguments and stops at once.
    let fake = base.join("claude");
    let runs = base.join("runs");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho \"==run== $*\" >> {runs}\necho '{{\"session_id\":\"s1\"}}' | {BIN} hook session-start >/dev/null\n\
             echo '{{}}' | {BIN} hook stop >/dev/null\n",
            runs = runs.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_STOP_WAIT", "0")
            .env("SWITCHBOARD_WAKE_DELAY_SECS", "2")
            .env("SWITCHBOARD_CONFLICT_SECS", "0")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let runs_now = || std::fs::read_to_string(&runs).unwrap_or_default();
    run(&["spawn", "some work"]);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !run(&["status"]).contains("agent-1      idle") {
        assert!(
            std::time::Instant::now() < deadline,
            "agent-1 never went idle"
        );
        thread::sleep(Duration::from_millis(100));
    }

    // An FYI from another agent waits for agent-1's next run.
    env.mcp(
        "agent-2",
        &[(
            "send",
            json!({"to": "agent-1", "subject": "fyi: renamed util", "body": "x"}),
        )],
    );
    thread::sleep(Duration::from_millis(2500));
    assert_eq!(
        runs_now().matches("==run==").count(),
        1,
        "info does not wake: {}",
        runs_now()
    );

    // A question and the human's note, close together: one resume for both.
    env.mcp(
        "agent-2",
        &[(
            "send",
            json!({"to": "agent-1", "subject": "which port?", "body": "x", "kind": "question"}),
        )],
    );
    run(&["mail", "send", "agent-1", "also update the docs"]);
    thread::sleep(Duration::from_millis(3500));
    let all = runs_now();
    assert_eq!(all.matches("==run==").count(), 2, "{all}");
    let resume = all.rsplit("==run==").next().unwrap();
    // The mail comes in full, the earlier FYI included, so the agent
    // needn't spend calls fetching it; and it is marked read.
    for part in ["which port?", "also update the docs", "fyi: renamed util"] {
        assert!(resume.contains(part), "{part} missing from {resume}");
    }
    let inbox = env.mcp("agent-1", &[("inbox", json!({}))]);
    assert!(
        !inbox[0].1.to_string().contains("which port?"),
        "{}",
        inbox[0].1
    );
    run(&["daemon", "--stop"]);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_finished_session_whose_stop_hook_was_cut_short_goes_idle() {
    let env = Env::new("cut-short");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "init"],
    ] {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }
    // A run that completes, then exits without its Stop hook marking it
    // idle: what happens when Claude Code kills the hook at its timeout.
    let fake = base.join("claude");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho '{{\"session_id\":\"s1\"}}' | {BIN} hook session-start >/dev/null\n\
             echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\"}}'\n\
             echo '{{\"type\":\"result\",\"subtype\":\"success\",\"num_turns\":4,\"total_cost_usd\":0.1}}'\n\
             sleep 1\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_WATCHDOG_SECS", "1")
            .env("SWITCHBOARD_CONFLICT_SECS", "0")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["spawn", "some work"]);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut status = run(&["status"]);
    while !status.contains("agent-1      idle") {
        assert!(std::time::Instant::now() < deadline, "{status}");
        thread::sleep(Duration::from_millis(200));
        status = run(&["status"]);
    }
    assert!(
        status.contains("claimed agent-1"),
        "it keeps its task: {status}"
    );
    assert!(!run(&["mail"]).contains("stopped unexpectedly"));
    run(&["daemon", "--stop"]);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_task_whose_agents_keep_crashing_leaves_the_queue() {
    let env = Env::new("max-failures");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "init"],
    ] {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }
    // Every run dies mid-way.
    let fake = base.join("claude");
    std::fs::write(&fake, "#!/bin/sh\nsleep 1\nexit 1\n").unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_WATCHDOG_SECS", "1")
            .env("SWITCHBOARD_SCHEDULE_SECS", "1")
            .env("SWITCHBOARD_CONFLICT_SECS", "0")
            .env("SWITCHBOARD_MAX_FAILURES", "2")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["task", "add", "doomed", "--queue"]);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut mail = String::new();
    while !mail.contains("off the queue") {
        assert!(
            std::time::Instant::now() < deadline,
            "never dropped: {mail}"
        );
        thread::sleep(Duration::from_millis(300));
        mail = run(&["mail"]);
    }
    assert!(mail.contains("#1 failed 2 times; off the queue"), "{mail}");
    thread::sleep(Duration::from_secs(3));
    let status = run(&["status"]);
    assert!(
        status.contains("agent-2") && !status.contains("agent-3"),
        "{status}"
    );
    assert!(status.contains("#1    open"), "{status}");
    run(&["daemon", "--stop"]);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_dependent_task_starts_from_its_dependencies_work() {
    let env = Env::new("inherit");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("shared.txt"), "one\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    // A stand-in that records each agent's prompt outside its worktree.
    let fake = base.join("claude");
    let prompts = base.join("prompts");
    std::fs::create_dir_all(&prompts).unwrap();
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'/\"$(basename \"$PWD\")\"\nexit 0\n",
            prompts.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_WATCHDOG_SECS", "3600")
            .envs(GIT_IDENTITY)
            .env("SWITCHBOARD_CONFLICT_SECS", "0")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let finish = |name: &str, file: &str, body: &str| {
        let wt = worktrees.join(name);
        std::fs::write(wt.join(file), body).unwrap();
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "-q", "-m", file]);
        env.mcp(name, &[("done", json!({"summary": "finished"}))]);
    };
    // Two finished tasks that don't merge cleanly with each other, one
    // that does, and a task that depends on all three.
    run(&["spawn", "add a"]);
    finish("agent-1", "a.txt", "a\n");
    run(&["spawn", "add b"]);
    finish("agent-2", "b.txt", "b\n");
    run(&["spawn", "edit shared"]);
    std::fs::write(worktrees.join("agent-1").join("shared.txt"), "ONE\n").unwrap();
    git(&worktrees.join("agent-1"), &["commit", "-qam", "shared"]);
    finish("agent-3", "shared.txt", "uno\n");
    run(&["task", "add", "use them", "-d", "1", "2", "3"]);

    let out = run(&["spawn", "4"]);
    assert!(
        out.contains("#1's work") && out.contains("#2's work"),
        "{out}"
    );
    assert!(out.contains("not #3's work"), "{out}");
    let wt = worktrees.join("agent-4");
    assert!(wt.join("a.txt").exists() && wt.join("b.txt").exists());
    assert_eq!(
        std::fs::read_to_string(wt.join("shared.txt")).unwrap(),
        "ONE\n"
    );
    assert_eq!(git(&wt, &["status", "--porcelain"]), "");
    // The agent runs detached: wait for it to have started.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let prompt = loop {
        match std::fs::read_to_string(prompts.join("agent-4")) {
            Ok(p) if p.contains("#4") => break p,
            _ if std::time::Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            r => panic!("agent-4 never started: {r:?}"),
        }
    };
    assert!(
        prompt.contains("already includes the finished work of #1"),
        "{prompt}"
    );
    assert!(
        prompt.contains("#3 (`switchboard/agent-3`), which could not be merged"),
        "{prompt}"
    );

    // Its work lands after theirs, as a straight line on main.
    finish("agent-4", "d.txt", "d\n");
    let out = run(&["land", "agent-1", "agent-2", "agent-4"]);
    assert_eq!(out.matches("landed").count(), 3, "{out}");
    for f in ["a.txt", "b.txt", "d.txt"] {
        assert!(repo.join(f).exists(), "{f} not on main");
    }
    assert_eq!(
        git(&repo, &["rev-list", "--merges", "--count", "main"]).trim(),
        "0"
    );
    run(&["daemon", "--stop"]);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_headless_agent_ends_its_session_once_done() {
    let env = Env::new("end-on-done");
    env.cli(&["task", "add", "ship parser", "-b", "Parse the config file."]);
    env.mcp("agent-1", &[("claim", json!({"id": 1}))]);
    let headless = [("SWITCHBOARD_HEADLESS", "1")];

    // A first start adds nothing the spawn prompt already says; a resumed
    // session hears its task again.
    let start = |source: &str| {
        env.hook(
            "agent-1",
            "session-start",
            json!({"session_id": "s1", "source": source}),
            &headless,
        )
    };
    assert!(start("startup").is_none());
    let resumed = start("resume").unwrap().to_string();
    assert!(resumed.contains("Parse the config file."), "{resumed}");

    let after_done = || {
        env.hook(
            "agent-1",
            "post-tool-use",
            json!({"session_id": "s1", "tool_name": "mcp__switchboard__done",
                   "tool_input": {}, "tool_response": [{"type": "text", "text": "{}"}]}),
            &headless,
        )
    };
    // Mail waiting: the agent keeps going and hears about it.
    env.cli(&["mail", "send", "agent-1", "one more thing"]);
    let v = after_done().unwrap();
    assert_ne!(v["continue"], false, "{v}");
    assert!(v.to_string().contains("one more thing"), "{v}");
    // No mail: the session ends and the agent is idle, ready to be woken.
    let v = after_done().unwrap();
    assert_eq!(v["continue"], false, "{v}");
    let status = env.cli(&["status"]);
    assert!(status.contains("agent-1      idle"), "{status}");
    // Other tools, or a session the human runs, never end like this.
    let bash = env.hook(
        "agent-1",
        "post-tool-use",
        json!({"session_id": "s1", "tool_name": "Bash", "tool_input": {"command": "ls"},
               "tool_response": {"stdout": "", "stderr": ""}}),
        &headless,
    );
    assert!(bash.is_none(), "{bash:?}");
    let interactive = env.hook(
        "agent-1",
        "post-tool-use",
        json!({"session_id": "s1", "tool_name": "mcp__switchboard__done", "tool_response": []}),
        &[],
    );
    assert!(interactive.is_none(), "{interactive:?}");
}

#[test]
fn agents_and_plan_use_the_configured_models() {
    let env = Env::new("models");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join(".switchboard.toml"),
        "model = \"sonnet\"\nplan_model = \"opus\"\n",
    )
    .unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."],
        &["commit", "-q", "-m", "init"],
    ] {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }
    // Records each run's arguments; as a planner, answers with a one-task plan.
    let fake = base.join("claude");
    let runs = base.join("runs");
    std::fs::create_dir_all(&runs).unwrap();
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{runs}'/\"$(basename \"$PWD\")\"\n\
             case \"$*\" in *--json-schema*) echo '{{\"structured_output\":{{\"tasks\":[{{\"key\":\"a\",\"title\":\"do a\",\"body\":\"b\",\"depends_on\":[]}}]}}}}';; esac\nexit 0\n",
            runs = runs.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_WATCHDOG_SECS", "3600")
            .env("SWITCHBOARD_SCHEDULE_SECS", "3600")
            .env("SWITCHBOARD_CONFLICT_SECS", "0")
            .env_remove("ANTHROPIC_MODEL")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let args_of = |dir: &str| {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(a) = std::fs::read_to_string(runs.join(dir)) {
                break a;
            }
            assert!(std::time::Instant::now() < deadline, "{dir} never ran");
            thread::sleep(Duration::from_millis(50));
        }
    };
    let model = |args: &str| {
        let lines: Vec<&str> = args.lines().collect();
        let i = lines
            .iter()
            .position(|l| *l == "--model")
            .expect("no --model");
        assert_eq!(
            lines.iter().filter(|l| **l == "--model").count(),
            1,
            "{args}"
        );
        lines[i + 1].to_owned()
    };

    run(&["plan", "goal", "--yes"]);
    assert_eq!(model(&args_of("repo")), "opus");
    run(&["spawn", "first"]);
    assert_eq!(model(&args_of("agent-1")), "sonnet");
    run(&["spawn", "second", "--", "--model", "haiku"]);
    assert_eq!(model(&args_of("agent-2")), "haiku");
    // The stand-in isn't a real Claude Code, so doctor reports problems;
    // the model line is what matters here.
    let doctor = env
        .cmd(None)
        .current_dir(&repo)
        .env("SWITCHBOARD_CLAUDE_BIN", &fake)
        .arg("doctor")
        .output()
        .unwrap();
    let doctor = String::from_utf8_lossy(&doctor.stdout);
    assert!(
        doctor.contains("agents: sonnet (.switchboard.toml); plan: opus (.switchboard.toml)"),
        "{doctor}"
    );
    run(&["daemon", "--stop"]);
    let _ = std::fs::remove_dir_all(&base);
}

/// Processes (pid, command with environment) whose environment names this
/// test's state dir.
fn processes_of(env: &Env) -> Vec<(i32, String)> {
    let name = env.home.file_name().unwrap().to_string_lossy().into_owned();
    let out = Command::new("ps")
        .args(["axeww", "-o", "pid=,command="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| {
            l.split(' ')
                .any(|w| w.starts_with("SWITCHBOARD_HOME=") && w.ends_with(&name))
        })
        .filter_map(|l| {
            let (pid, rest) = l.trim_start().split_once(' ')?;
            Some((pid.parse().ok()?, rest.to_owned()))
        })
        .collect()
}

fn daemon_running(env: &Env) -> bool {
    processes_of(env)
        .iter()
        .any(|(_, c)| c.starts_with(&format!("{BIN} daemon")))
}

/// Polls `check` for up to `secs` seconds.
fn eventually(secs: u64, mut check: impl FnMut() -> bool) -> bool {
    for _ in 0..secs * 4 {
        if check() {
            return true;
        }
        thread::sleep(Duration::from_millis(250));
    }
    check()
}

#[test]
fn what_an_agent_leaves_running_is_stopped_after_its_session() {
    let env = Env::new("leftovers");
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "-q"][..],
        &["commit", "-q", "--allow-empty", "-m", "init"],
    ] {
        let ok = Command::new("git")
            .args(args)
            .envs(GIT_IDENTITY)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }
    // A session that starts a "server" in the background, another that
    // detaches into its own session, and ends without either.
    let fake = base.join("harness");
    std::fs::write(
        &fake,
        "#!/bin/sh\nsleep 297 &\nperl -MPOSIX -e 'POSIX::setsid(); exec @ARGV' sleep 298 &\nsleep 3\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let out = env
        .cmd(None)
        .current_dir(&repo)
        .env("SWITCHBOARD_CLAUDE_BIN", &fake)
        .env("SWITCHBOARD_WORKTREES", &worktrees)
        .env("SWITCHBOARD_WATCHDOG_SECS", "1")
        .args(["spawn", "serve it"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // By command line: macOS hides the environment of Apple's binaries.
    let sleeps = || {
        let out = Command::new("ps")
            .args(["ax", "-o", "command="])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|c| ["sleep 297", "sleep 298"].contains(&c.trim()))
            .count()
    };
    // Kept while the agent works: it may still be using them.
    assert!(eventually(5, || sleeps() == 2), "the harness did not start");
    assert!(env.cli(&["status"]).contains("agent-1      active"));
    // Stopped once its session is over.
    assert!(eventually(20, || sleeps() == 0), "still running");
    let log = std::fs::read_to_string(env.home.join("switchboard.log")).unwrap_or_default();
    assert!(log.contains("that agent-1 left running: sleep 29"), "{log}");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn the_daemon_exits_when_idle_or_when_its_state_is_removed() {
    let env = Env::new("idle-exit");
    let start = |idle: &str| {
        let out = env
            .cmd(None)
            .env("SWITCHBOARD_WATCHDOG_SECS", "1")
            .env("SWITCHBOARD_IDLE_EXIT_SECS", idle)
            .arg("status")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    start("2");
    assert!(daemon_running(&env));
    assert!(
        eventually(10, || !daemon_running(&env)),
        "still running after idling"
    );
    // The next command starts it again.
    start("0");
    assert!(daemon_running(&env));
    thread::sleep(Duration::from_secs(3));
    assert!(daemon_running(&env), "exited with idle exit off");
    std::fs::remove_dir_all(&env.home).unwrap();
    assert!(
        eventually(10, || !daemon_running(&env)),
        "running after its state was removed"
    );
}

/// A repository at `<home>.repo/repo` with `config` as its
/// `.switchboard.toml`, and a harness script; returns (repo, worktrees,
/// harness).
fn repo_with(env: &Env, config: &str, harness: &str) -> (PathBuf, PathBuf, PathBuf) {
    let base = env.home.with_extension("repo");
    let (repo, worktrees) = (base.join("repo"), base.join("worktrees"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join(".switchboard.toml"), config).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."],
        &["commit", "-q", "-m", "init"],
    ] {
        let ok = Command::new("git")
            .args(args)
            .envs(GIT_IDENTITY)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }
    let fake = base.join("harness");
    std::fs::write(&fake, harness).unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    (repo, worktrees, fake)
}

#[test]
fn an_agent_over_its_memory_limit_loses_its_biggest_process() {
    let env = Env::new("memory-limit");
    // The agent runs something that holds 300 MB, then keeps working.
    let (repo, worktrees, fake) = repo_with(
        &env,
        "[resources]\nagent_memory_mb = 100\n",
        "#!/bin/sh\npython3 -c \"import time; b = b'x' * (300 << 20); time.sleep(120)\"\nsleep 30\n",
    );
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_WATCHDOG_SECS", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["spawn", "crunch numbers"]);
    let hog = || {
        let out = Command::new("ps")
            .args(["ax", "-o", "command="])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|c| c.contains("b'x' * (300 << 20)"))
    };
    assert!(eventually(5, hog), "the harness did not start");
    assert!(eventually(20, || !hog()), "still running past the limit");
    let mail = run(&["mail"]);
    assert!(mail.contains("over its memory limit"), "{mail}");
    // The agent itself keeps working.
    let status = run(&["status"]);
    assert!(status.contains("agent-1      active"), "{status}");
    assert!(status.contains("memory      "), "{status}");
    let _ = std::fs::remove_dir_all(env.home.with_extension("repo"));
}

#[test]
fn no_agent_starts_while_memory_is_low() {
    let env = Env::new("memory-floor");
    // A floor no machine meets.
    let (repo, worktrees, fake) = repo_with(
        &env,
        "[resources]\nmin_free_mb = 100000000\n",
        "#!/bin/sh\nsleep 30\n",
    );
    let run = |args: &[&str]| {
        let out = env
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_SCHEDULE_SECS", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["task", "add", "build it"]);
    run(&["task", "queue", "1"]);
    assert!(
        eventually(10, || run(&["mail"])
            .contains("agents waiting: memory is low")),
        "{}",
        run(&["mail"])
    );
    assert!(!run(&["status"]).contains("agent-1"), "started anyway");
    // Lower the floor: the task starts, and the human hears so.
    std::fs::write(
        repo.join(".switchboard.toml"),
        "[resources]\nmin_free_mb = 0\n",
    )
    .unwrap();
    assert!(eventually(10, || run(&["status"]).contains("agent-1      active")));
    assert!(run(&["mail"]).contains("memory freed up"));
    let _ = std::fs::remove_dir_all(env.home.with_extension("repo"));
}
