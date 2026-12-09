//! Synthetic stress tests: many simulated agents against one daemon, with no
//! model calls. Opt-in, since they take minutes:
//!
//!     cargo test --release -p switchboard --test stress -- --ignored --nocapture
//!
//! Scale with STRESS_AGENTS (default 40) and STRESS_SECS (default 20).
//! Each test prints a report and fails on any broken invariant.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_switchboard");

/// Spawns one child at a time. Many threads spawn here, and a pipe cannot be
/// made close-on-exec atomically on macOS: a child forked by one thread
/// could inherit another's pipe end and hold it open, so a hook never sees
/// the end of its input.
static SPAWN: Mutex<()> = Mutex::new(());

fn spawn(cmd: &mut Command) -> Child {
    let _one_at_a_time = SPAWN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cmd.spawn().unwrap()
}

fn env_num(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A scratch state directory for one test, removed afterwards.
struct Home {
    dir: PathBuf,
}

impl Home {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("sb-stress-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn cmd(&self, agent: Option<&str>) -> Command {
        let mut c = Command::new(BIN);
        c.env("SWITCHBOARD_HOME", &self.dir)
            .env("SWITCHBOARD_PLAN", "api")
            .env("SWITCHBOARD_WAKE_DELAY_SECS", "0")
            .env("SWITCHBOARD_START_STAGGER_SECS", "0")
            .env_remove("SWITCHBOARD_AGENT")
            .env_remove("SWITCHBOARD_HEADLESS")
            .env_remove("SWITCHBOARD_WORKTREE")
            .env_remove("SWITCHBOARD_NTFY_TOPIC");
        if let Some(a) = agent {
            c.env("SWITCHBOARD_AGENT", a);
        }
        c
    }

    fn cli(&self, args: &[&str]) -> String {
        let out = self.cmd(None).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open_with_flags(
            self.dir.join("switchboard.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap()
    }

    /// Run a hook as Claude Code would: a new process, JSON on stdin.
    fn hook(
        &self,
        agent: &str,
        event: &str,
        input: &Value,
        extra: &[(&str, &str)],
    ) -> (Duration, String) {
        let started = Instant::now();
        let mut child = spawn(
            self.cmd(Some(agent))
                .args(["hook", event])
                .envs(extra.iter().copied())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        );
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.trim().is_empty(),
            "hook {event} for {agent}: {stderr}"
        );
        (started.elapsed(), String::from_utf8(out.stdout).unwrap())
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.cmd(None).args(["daemon", "--stop"]).output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A long-lived MCP server process, as a Claude Code session keeps one.
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Mcp {
    fn start(home: &Home, agent: &str) -> Self {
        let mut child = spawn(
            home.cmd(Some(agent))
                .arg("mcp")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit()),
        );
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut m = Self {
            child,
            stdin,
            stdout,
            next: 0,
        };
        m.rpc(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "stress", "version": "0"}}),
        );
        m
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let msg = json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params});
        writeln!(self.stdin, "{msg}").unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad reply {line:?}: {e}"))
    }

    /// Call a tool; Ok(result) or Err(error text).
    fn call(&mut self, tool: &str, args: Value) -> Result<Value, String> {
        let r = self.rpc("tools/call", json!({"name": tool, "arguments": args}));
        let text = r["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if r["result"]["isError"] == true {
            Err(text)
        } else {
            Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Latency samples per operation, summarized as percentiles.
#[derive(Default)]
struct Stats {
    samples: BTreeMap<&'static str, Vec<Duration>>,
}

impl Stats {
    fn add(&mut self, op: &'static str, d: Duration) {
        self.samples.entry(op).or_default().push(d);
    }

    fn merge(&mut self, other: Stats) {
        for (k, v) in other.samples {
            self.samples.entry(k).or_default().extend(v);
        }
    }

    fn print(&mut self, secs: f64) {
        println!(
            "  {:<22} {:>7} {:>8} {:>8} {:>8} {:>8} {:>8}",
            "op", "count", "per sec", "p50", "p95", "p99", "max"
        );
        for (op, v) in &mut self.samples {
            v.sort();
            let p = |q: f64| v[((v.len() as f64 - 1.0) * q) as usize];
            let ms = |d: Duration| format!("{:.1}ms", d.as_secs_f64() * 1000.0);
            println!(
                "  {:<22} {:>7} {:>8.0} {:>8} {:>8} {:>8} {:>8}",
                op,
                v.len(),
                v.len() as f64 / secs,
                ms(p(0.5)),
                ms(p(0.95)),
                ms(p(0.99)),
                ms(*v.last().unwrap())
            );
        }
    }
}

/// Small deterministic generator, so runs are repeatable.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn edit(file: &str) -> Value {
    json!({"session_id": "s", "cwd": "/repo", "hook_event_name": "PreToolUse",
        "tool_name": "Edit", "tool_input": {"file_path": format!("/repo/{file}")}})
}

fn daemon_rss_kb(home: &Home) -> Option<u64> {
    let out = Command::new("pgrep")
        .args(["-f", &format!("{BIN} daemon")])
        .output()
        .ok()?;
    let pids = String::from_utf8_lossy(&out.stdout).to_string();
    pids.lines().find_map(|pid| {
        let env = Command::new("ps")
            .args(["-o", "rss=", "-p", pid.trim()])
            .output()
            .ok()?;
        let _ = home;
        String::from_utf8_lossy(&env.stdout).trim().parse().ok()
    })
}

/// Many agents doing what agents do, all at once: heartbeats after every
/// tool call, edits that take and respect locks, mail, inbox reads and
/// releases. Checks that no file is ever held exclusively by two agents and
/// that every message is delivered exactly once.
#[test]
#[ignore]
fn many_agents_under_load() {
    let agents = env_num("STRESS_AGENTS", 40);
    let secs = env_num("STRESS_SECS", 20) as u64;
    let files: Vec<String> = (0..agents * 3 / 4 + 1)
        .map(|i| format!("src/m{i}.rs"))
        .collect();
    let home = Arc::new(Home::new("load"));
    home.cli(&["status"]);
    let wt = [("SWITCHBOARD_WORKTREE", "/repo")];
    let names: Vec<String> = (1..=agents).map(|i| format!("agent-{i}")).collect();
    // Register everyone first, so any agent can mail any other.
    for n in &names {
        home.hook(n, "post-tool-use", &json!({}), &wt);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let violations = Arc::new(Mutex::new(Vec::<String>::new()));
    let checks = Arc::new(AtomicUsize::new(0));
    let checker = {
        let (home, stop, violations, checks) = (
            home.clone(),
            stop.clone(),
            violations.clone(),
            checks.clone(),
        );
        thread::spawn(move || {
            let db = home.db();
            while !stop.load(Ordering::Relaxed) {
                let mut q = db
                    .prepare(
                        "SELECT resource, group_concat(holder) FROM leases \
                         WHERE exclusive = 1 AND expires_at > ?1 GROUP BY resource HAVING count(*) > 1",
                    )
                    .unwrap();
                let rows: Vec<String> = q
                    .query_map([now()], |r| {
                        Ok(format!(
                            "{} held by {}",
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?
                        ))
                    })
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                violations.lock().unwrap().extend(rows);
                checks.fetch_add(1, Ordering::Relaxed);
                thread::sleep(Duration::from_millis(20));
            }
        })
    };

    let started = Instant::now();
    let deadline = started + Duration::from_secs(secs);
    let workers: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, me)| {
            let (home, names, files, me) = (home.clone(), names.clone(), files.clone(), me.clone());
            thread::spawn(move || {
                let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ ((i as u64 + 1) * 0x1000_0001));
                let mut mcp = Mcp::start(&home, &me);
                let mut stats = Stats::default();
                let mut sent = Vec::new();
                let mut received = Vec::new();
                let mut denied = 0usize;
                let mut seq = 0;
                while Instant::now() < deadline {
                    let roll = rng.below(100);
                    let t = Instant::now();
                    if roll < 40 {
                        let (d, _) = home.hook(&me, "post-tool-use", &json!({}), &wt);
                        stats.add("hook post-tool-use", d);
                    } else if roll < 65 {
                        let file = &files[rng.below(files.len())];
                        let (d, out) = home.hook(&me, "pre-tool-use", &edit(file), &wt);
                        stats.add("hook pre-tool-use", d);
                        if out.contains("\"deny\"") {
                            denied += 1;
                        }
                    } else if roll < 80 {
                        let to = &names[rng.below(names.len())];
                        if *to == me {
                            continue;
                        }
                        seq += 1;
                        let subject = format!("{me}#{seq}");
                        mcp.call("send", json!({"to": to, "subject": subject, "body": "x"}))
                            .unwrap();
                        stats.add("mcp send", t.elapsed());
                        sent.push((to.clone(), subject));
                    } else if roll < 92 {
                        let inbox = mcp.call("inbox", json!({"mark_read": true})).unwrap();
                        stats.add("mcp inbox", t.elapsed());
                        received.extend(subjects(&inbox));
                    } else {
                        mcp.call("release", json!({})).unwrap();
                        stats.add("mcp release", t.elapsed());
                    }
                }
                (me, mcp, stats, sent, received, denied)
            })
        })
        .collect();

    let mut stats = Stats::default();
    let mut sent_all: HashMap<String, Vec<String>> = HashMap::new();
    let mut received_all: HashMap<String, Vec<String>> = HashMap::new();
    let mut denied = 0;
    let mut sessions = Vec::new();
    for w in workers {
        let (me, mcp, s, sent, received, d) = w.join().expect("agent thread panicked");
        stats.merge(s);
        for (to, subject) in sent {
            sent_all.entry(to).or_default().push(subject);
        }
        received_all.entry(me.clone()).or_default().extend(received);
        denied += d;
        sessions.push((me, mcp));
    }
    let elapsed = started.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    checker.join().unwrap();
    // Drain what is still unread.
    for (me, mcp) in &mut sessions {
        let inbox = mcp.call("inbox", json!({"mark_read": true})).unwrap();
        received_all
            .entry(me.clone())
            .or_default()
            .extend(subjects(&inbox));
        assert!(subjects(&mcp.call("inbox", json!({"mark_read": true})).unwrap()).is_empty());
    }

    let mut lost = 0;
    let mut dup = 0;
    for (to, expected) in &sent_all {
        let got = received_all.get(to).cloned().unwrap_or_default();
        let set: HashSet<&String> = got.iter().collect();
        dup += got.len() - set.len();
        lost += expected.iter().filter(|s| !set.contains(s)).count();
    }
    let messages: usize = sent_all.values().map(Vec::len).sum();
    let violations = violations.lock().unwrap().clone();

    println!("\n== {agents} agents for {elapsed:.0}s ==");
    stats.print(elapsed);
    println!(
        "  edits denied by another agent's lock: {denied}\n  messages: {messages} sent, {lost} lost, {dup} delivered twice\n  lock invariant checks: {}, violations: {}\n  daemon RSS: {} KiB",
        checks.load(Ordering::Relaxed),
        violations.len(),
        daemon_rss_kb(&home).map_or("?".into(), |k| k.to_string())
    );
    assert!(
        violations.is_empty(),
        "exclusive locks held twice: {violations:?}"
    );
    assert_eq!((lost, dup), (0, 0), "mail must arrive exactly once");
}

fn subjects(inbox: &Value) -> Vec<String> {
    inbox
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["subject"].as_str().map(str::to_owned))
        .collect()
}

/// Every agent idle in its Stop hook, waiting for mail, at once; then mail
/// for each. All must wake with their message, quickly.
#[test]
#[ignore]
fn many_agents_waiting_for_mail() {
    let agents = env_num("STRESS_AGENTS", 40);
    let home = Arc::new(Home::new("wait"));
    home.cli(&["status"]);
    let names: Vec<String> = (1..=agents).map(|i| format!("agent-{i}")).collect();
    for n in &names {
        home.hook(
            n,
            "post-tool-use",
            &json!({}),
            &[("SWITCHBOARD_WORKTREE", "/repo")],
        );
    }
    let waiters: Vec<_> = names
        .iter()
        .map(|n| {
            let (home, n) = (home.clone(), n.clone());
            thread::spawn(move || {
                let (d, out) = home.hook(
                    &n,
                    "stop",
                    &json!({"session_id": n}),
                    &[
                        ("SWITCHBOARD_HEADLESS", "1"),
                        ("SWITCHBOARD_STOP_WAIT", "60"),
                    ],
                );
                (n, d, out)
            })
        })
        .collect();
    // Let every hook reach its wait.
    thread::sleep(Duration::from_secs(2));
    let sent_at = Instant::now();
    for n in &names {
        home.cli(&["mail", "send", n, &format!("wake {n}"), "-m", "go"]);
    }
    let send_secs = sent_at.elapsed().as_secs_f64();
    let mut woke = Vec::new();
    for w in waiters {
        let (n, d, out) = w.join().unwrap();
        assert!(
            out.contains(&format!("wake {n}")),
            "{n} woke without its mail: {out}"
        );
        woke.push(d);
    }
    woke.sort();
    println!(
        "\n== {agents} agents waiting in their Stop hook ==\n  sending {agents} messages took {send_secs:.2}s\n  every waiter woke with its message; slowest hook returned {:.2}s after the first send",
        (woke.last().unwrap().as_secs_f64() - 2.0).max(0.0)
    );
}

/// A git repository with a commit, for spawn.
fn repo(base: &Path, files: usize) -> PathBuf {
    let repo = base.join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    for i in 0..files {
        std::fs::write(repo.join(format!("src/f{i}.txt")), format!("line {i}\n")).unwrap();
    }
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."],
        &["commit", "-q", "-m", "init"],
    ] {
        git(&repo, args);
    }
    repo
}

fn git(dir: &Path, args: &[&str]) -> String {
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
}

/// The scheduler and watchdog together: a queue of tasks worked by agents
/// that finish, or crash about one time in five, while the daemon is
/// restarted halfway. Every task must end done, no more than max_agents
/// may ever run at once, and no task may be held by two agents.
#[test]
#[ignore]
fn scheduler_with_crashes_and_a_restart() {
    let tasks = env_num("STRESS_TASKS", 30);
    let max_agents = 5;
    let home = Home::new("sched");
    let repo = repo(&home.dir, 10);
    std::fs::write(
        repo.join(".switchboard.toml"),
        format!("max_agents = {max_agents}\n"),
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "config"]);
    // A stand-in agent: works for a moment, then reports done through MCP,
    // unless it is one of the ones that crash.
    let fake = home.dir.join("claude");
    std::fs::write(
        &fake,
        format!(
            r#"#!/bin/sh
echo '{{"session_id":"s"}}' | {BIN} hook session-start >/dev/null
sleep 0.$(( $$ % 9 + 1 ))
if [ $(( $$ % 5 )) -eq 0 ]; then exit 1; fi
printf '%s\n%s\n' '{{"jsonrpc":"2.0","id":0,"method":"initialize","params":{{"protocolVersion":"2025-06-18","capabilities":{{}},"clientInfo":{{"name":"f","version":"0"}}}}}}' '{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"done","arguments":{{"summary":"ok"}}}}}}' | {BIN} mcp >/dev/null
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = home
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", home.dir.join("worktrees"))
            .env("SWITCHBOARD_WATCHDOG_SECS", "1")
            .env("SWITCHBOARD_SCHEDULE_SECS", "1")
            // Crashes here are random, not a broken task: retry as needed.
            .env("SWITCHBOARD_MAX_FAILURES", "1000")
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
    let ids: Vec<String> = (1..=tasks)
        .map(|i| {
            let out = run(&["task", "add", &format!("task {i}")]);
            out.split_whitespace()
                .next()
                .unwrap()
                .trim_start_matches('#')
                .to_owned()
        })
        .collect();
    let mut args = vec!["task", "queue"];
    args.extend(ids.iter().map(String::as_str));
    let started = Instant::now();
    run(&args);

    let db = home.db();
    let mut peak = 0;
    let mut restarted = false;
    let deadline = started + Duration::from_secs(180);
    loop {
        let active: usize = db
            .query_row(
                "SELECT count(*) FROM agents WHERE status = 'active'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap() as usize;
        peak = peak.max(active);
        let done: usize = db
            .query_row(
                "SELECT count(*) FROM tasks WHERE status = 'done'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap() as usize;
        if done == tasks || Instant::now() > deadline {
            break;
        }
        if !restarted && done >= tasks / 2 {
            run(&["daemon", "--stop"]);
            run(&["status"]);
            restarted = true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let elapsed = started.elapsed().as_secs_f64();
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    let done = count("SELECT count(*) FROM tasks WHERE status = 'done'");
    let failed = count("SELECT count(*) FROM agents WHERE status = 'failed'");
    let spawned = count("SELECT count(*) FROM agents");
    let failed_starts =
        count("SELECT count(*) FROM messages WHERE subject LIKE 'could not start%'");
    println!(
        "\n== scheduler: {tasks} queued tasks, max_agents {max_agents} ==\n  all done: {} ({done}/{tasks}) in {elapsed:.1}s\n  agents started: {spawned}, crashed and retried: {failed}, starts that failed: {failed_starts}\n  peak concurrently active: {peak}\n  daemon restarted halfway: {restarted}",
        done == tasks as i64
    );
    assert_eq!(
        done, tasks as i64,
        "every task finishes despite crashes and the restart"
    );
    assert!(
        peak <= max_agents,
        "ran {peak} agents at once, limit {max_agents}"
    );
    assert_eq!(failed_starts, 0);
    run(&["daemon", "--stop"]);
}

/// Git at scale: agents on a repository with thousands of files. Times
/// spawning, the pairwise checks conflict detection runs every minute, and
/// cleaning up.
#[test]
#[ignore]
fn git_at_scale() {
    let agents = env_num("STRESS_GIT_AGENTS", 15);
    let files = env_num("STRESS_GIT_FILES", 5000);
    let home = Home::new("git");
    let repo = repo(&home.dir, files);
    let fake = home.dir.join("claude");
    std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let worktrees = home.dir.join("worktrees");
    let run = |args: &[&str]| {
        let out = home
            .cmd(None)
            .current_dir(&repo)
            .env("SWITCHBOARD_CLAUDE_BIN", &fake)
            .env("SWITCHBOARD_WORKTREES", &worktrees)
            .env("SWITCHBOARD_WATCHDOG_SECS", "3600")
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
    let t = Instant::now();
    for i in 1..=agents {
        run(&["spawn", &format!("work {i}")]);
    }
    let spawn_secs = t.elapsed().as_secs_f64();
    // Each agent commits a few files of its own and one shared file.
    for i in 1..=agents {
        let wt = worktrees.join(format!("agent-{i}"));
        for f in [i, i + agents, 0] {
            std::fs::write(wt.join(format!("src/f{f}.txt")), format!("agent {i}\n")).unwrap();
        }
        git(&wt, &["commit", "-qam", "work"]);
        std::fs::write(wt.join(format!("src/f{}.txt", i + 2 * agents)), "dirty\n").unwrap();
    }
    // What one conflict scan runs: per pair a merge-tree and two diffs, plus
    // an uncommitted-changes check per agent.
    let t = Instant::now();
    let mut conflicts = 0;
    for i in 1..=agents {
        let wt = worktrees.join(format!("agent-{i}"));
        git(&wt, &["diff", "--name-only", "HEAD"]);
        for j in i + 1..=agents {
            let (a, b) = (
                format!("switchboard/agent-{i}"),
                format!("switchboard/agent-{j}"),
            );
            let out = Command::new("git")
                .args([
                    "merge-tree",
                    "--write-tree",
                    "--name-only",
                    "--no-messages",
                    &a,
                    &b,
                ])
                .current_dir(&repo)
                .output()
                .unwrap();
            if out.status.code() == Some(1) {
                conflicts += 1;
            }
            git(&repo, &["diff", "--name-only", &format!("{a}...{b}")]);
            git(&repo, &["diff", "--name-only", &format!("{b}...{a}")]);
        }
    }
    let scan_secs = t.elapsed().as_secs_f64();
    let pairs = agents * (agents - 1) / 2;
    // Finish every agent so clean may take it.
    for i in 1..=agents {
        let input = format!(
            "{}\n{}\n",
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "s", "version": "0"}}}),
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "done", "arguments": {"summary": "ok"}}})
        );
        let mut c = home
            .cmd(Some(&format!("agent-{i}")))
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        c.wait().unwrap();
    }
    let t = Instant::now();
    let out = run(&["clean", "--force"]);
    let clean_secs = t.elapsed().as_secs_f64();
    println!(
        "\n== git: {agents} agents on {files} files ==\n  spawn (worktree + hooks): {spawn_secs:.1}s total, {:.2}s each\n  one conflict scan: {pairs} pairs in {scan_secs:.1}s ({conflicts} conflicting pairs)\n  clean --force: {clean_secs:.1}s",
        spawn_secs / agents as f64
    );
    assert_eq!(conflicts, pairs, "every pair conflicts on the shared file");
    assert_eq!(out.matches("cleaned up").count(), agents);
}
