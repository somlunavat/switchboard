//! The daemon: sole owner of the database. Serves newline-delimited JSON
//! requests on a Unix socket, one thread per connection.

use std::collections::HashMap;
use std::fs::{self, File, TryLockError};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use switchboard_core::api::{Request, Response, dispatch};
use switchboard_core::model::{Agent, AgentStatus, Kind, Message, SendArgs};
use switchboard_core::{HUMAN, Result as CoreResult, SYSTEM, Store};

use crate::config::Config;
use crate::conflicts::{self, Work};
use crate::{harness, notify, paths};

/// The Stop hook may wait at most this long in one request.
const MAX_WAIT_SECS: u64 = 3600;

/// How often the watchdog checks agents' processes.
const DEFAULT_WATCHDOG_SECS: u64 = 15;
/// How long finished state is kept; `SWITCHBOARD_RETENTION_DAYS=0` keeps
/// everything.
const DEFAULT_RETENTION_DAYS: i64 = 30;
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the scheduler looks for queued tasks to start agents on.
const DEFAULT_SCHEDULE_SECS: u64 = 5;
/// A spawn not yet visible as a claimed task counts against the limit for
/// at most this long.
const LAUNCH_GRACE: Duration = Duration::from_secs(120);

/// A woken agent resumes this long after the mail that woke it, so mail
/// arriving together is handled in one run.
const DEFAULT_WAKE_DELAY_SECS: u64 = 10;

/// A queued task whose agents have failed this many times is taken off the
/// queue instead of getting another; `SWITCHBOARD_MAX_FAILURES` overrides.
const DEFAULT_MAX_FAILURES: i64 = 3;

/// Agents the scheduler starts together launch this far apart, so later
/// ones can read the prompt cache the first one writes rather than each
/// writing it (a cache entry is readable once its first response starts).
const START_STAGGER: Duration = Duration::from_secs(5);

/// Paused agents resume this far apart once the usage limit resets, so they
/// do not all start at the same moment.
const RESUME_STAGGER: Duration = Duration::from_secs(5);

/// With no agent working and no request for this long, the daemon exits;
/// the next command starts it again. `SWITCHBOARD_IDLE_EXIT_SECS=0` keeps
/// it running.
const DEFAULT_IDLE_EXIT_SECS: u64 = 15 * 60;

/// How often agents' branches are checked against each other;
/// `SWITCHBOARD_CONFLICT_SECS=0` turns it off.
const DEFAULT_CONFLICT_SECS: u64 = 60;

struct Shared {
    home: PathBuf,
    /// The repository's main checkout, resolved once: the daemon's working
    /// directory may be a worktree that is later removed. None when the
    /// daemon runs outside a repository (SWITCHBOARD_HOME set elsewhere).
    repo: Option<PathBuf>,
    store: Mutex<Store>,
    /// Signalled whenever mail is committed; paired with `store`.
    mail: Condvar,
    notifier: Option<Sender<Message>>,
    /// Tasks the scheduler started an agent on, and when, until the agent
    /// shows up as having claimed them.
    launching: Mutex<HashMap<i64, Instant>>,
    /// Agents' log usage, read incrementally.
    meter: Mutex<crate::activity::Meter>,
    /// Agents woken and about to resume, with the mail they resume for.
    waking: Mutex<HashMap<String, Vec<Message>>>,
    /// Processes agents left running after their session ended, and how
    /// many watchdog passes have seen each.
    leftovers: Mutex<HashMap<i32, u8>>,
    /// What each agent's processes use: KB and how many, as last measured.
    memory: Mutex<HashMap<String, (u64, usize)>>,
    /// Processes stopped for an agent's memory limit, and how many passes
    /// have seen them still there.
    over_limit: Mutex<HashMap<i32, u8>>,
    /// Whether the scheduler is holding agents back for lack of memory.
    memory_held: Mutex<bool>,
    /// Processes known to be agents', kept across watchdog passes.
    owned: Mutex<crate::procs::Owned>,
    /// Open connections, and when the last request arrived.
    connections: AtomicUsize,
    last_request: Mutex<Instant>,
}

/// Run the daemon in the foreground. Returns immediately if another daemon
/// already owns `home`.
pub fn run(home: &Path) -> Result<()> {
    fs::create_dir_all(home)?;
    fs::set_permissions(home, fs::Permissions::from_mode(0o700))?;
    let lock = File::create(home.join("switchboard.lock"))?;
    // A daemon that is exiting removes its socket first: wait for its lock
    // rather than leave the client that started this one with no daemon.
    let mut tries = 0;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if tries < 30 && !paths::socket(home).exists() => {
                tries += 1;
                thread::sleep(Duration::from_millis(100));
            }
            Err(TryLockError::WouldBlock) => {
                eprintln!(
                    "switchboard: a daemon is already running for {}",
                    home.display()
                );
                return Ok(());
            }
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
    }

    let store = Store::open(&home.join("switchboard.db")).context("failed to open the database")?;
    let sock = paths::socket(home);
    let _ = fs::remove_file(&sock);
    let listener =
        UnixListener::bind(&sock).with_context(|| format!("failed to bind {}", sock.display()))?;
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))?;
    eprintln!(
        "switchboard: daemon {} listening on {}",
        std::process::id(),
        sock.display()
    );

    let repo = paths::main_checkout();
    if let Err(e) = &repo {
        eprintln!("switchboard: not in a repository, so no conflict checks or budgets: {e:#}");
    }
    let shared = Arc::new(Shared {
        home: home.to_owned(),
        repo: repo.ok(),
        store: Mutex::new(store),
        mail: Condvar::new(),
        notifier: notify::start(),
        launching: Mutex::new(HashMap::new()),
        meter: Mutex::new(crate::activity::Meter::default()),
        waking: Mutex::new(HashMap::new()),
        leftovers: Mutex::new(HashMap::new()),
        owned: Mutex::new(crate::procs::Owned::default()),
        memory: Mutex::new(HashMap::new()),
        over_limit: Mutex::new(HashMap::new()),
        memory_held: Mutex::new(false),
        connections: AtomicUsize::new(0),
        last_request: Mutex::new(Instant::now()),
    });
    let interval = std::env::var("SWITCHBOARD_WATCHDOG_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_WATCHDOG_SECS)
        .max(1);
    let retention = std::env::var("SWITCHBOARD_RETENTION_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_RETENTION_DAYS);
    let idle_exit = std::env::var("SWITCHBOARD_IDLE_EXIT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_IDLE_EXIT_SECS);
    shared.prune(retention);
    {
        let shared = shared.clone();
        thread::spawn(move || {
            let mut pruned = Instant::now();
            loop {
                thread::sleep(Duration::from_secs(interval));
                if !shared.home.exists() {
                    eprintln!("switchboard: {} is gone; exiting", shared.home.display());
                    std::process::exit(0);
                }
                shared.check_processes();
                shared.watch_processes();
                if idle_exit > 0 && shared.idle(Duration::from_secs(idle_exit)) {
                    eprintln!(
                        "switchboard: idle for {idle_exit}s; exiting (the next command starts it again)"
                    );
                    let _ = fs::remove_file(paths::socket(&shared.home));
                    std::process::exit(0);
                }
                if pruned.elapsed() >= PRUNE_EVERY {
                    shared.prune(retention);
                    pruned = Instant::now();
                }
            }
        });
    }
    let every = std::env::var("SWITCHBOARD_CONFLICT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_CONFLICT_SECS);
    if let Some(repo) = shared.repo.clone() {
        let shared = shared.clone();
        let every = std::env::var("SWITCHBOARD_SCHEDULE_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_SCHEDULE_SECS)
            .max(1);
        thread::spawn(move || {
            loop {
                shared.schedule(&repo);
                thread::sleep(Duration::from_secs(every));
            }
        });
    }
    match shared.repo.clone() {
        Some(repo) if every > 0 => {
            let shared = shared.clone();
            // Its own thread: git on large repositories must not delay the
            // process watchdog.
            thread::spawn(move || {
                loop {
                    thread::sleep(Duration::from_secs(every));
                    shared.check_conflicts(&repo);
                }
            });
        }
        _ => {}
    }
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let shared = shared.clone();
                thread::spawn(move || {
                    if let Err(e) = serve(&shared, s) {
                        eprintln!("switchboard: connection error: {e:#}");
                    }
                });
            }
            Err(e) => eprintln!("switchboard: accept failed: {e}"),
        }
    }
    drop(lock);
    Ok(())
}

fn serve(shared: &Arc<Shared>, stream: UnixStream) -> Result<()> {
    struct Open<'a>(&'a AtomicUsize);
    impl Drop for Open<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    shared.connections.fetch_add(1, Ordering::SeqCst);
    let _open = Open(&shared.connections);
    let reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        *shared
            .last_request
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
        let resp: Response = match serde_json::from_str::<Request>(&line) {
            Ok(req) if req.op == "shutdown" => {
                writeln!(writer, "{}", json!({ "ok": true }))?;
                let _ = fs::remove_file(paths::socket(&shared.home));
                std::process::exit(0);
            }
            Ok(req) => shared.handle(req).into(),
            Err(e) => Response {
                ok: false,
                result: Value::Null,
                error: Some(format!("bad request: {e}")),
            },
        };
        let mut out = serde_json::to_string(&resp)?;
        out.push('\n');
        writer.write_all(out.as_bytes())?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    timeout_secs: u64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn handle(self: &Arc<Self>, req: Request) -> CoreResult<Value> {
        if req.op == "memory" {
            return Ok(self.memory_report());
        }
        if req.op == "wait_mail" {
            let a: WaitArgs = serde_json::from_value(req.args)?;
            return self.wait_mail(&req.agent, a.timeout_secs.min(MAX_WAIT_SECS));
        }
        let mut store = self.lock();
        let result = dispatch(&mut store, &req.agent, &req.op, req.args);
        self.after_commit(store);
        result
    }

    /// What agents' processes use, as last measured, and the machine's
    /// memory now.
    fn memory_report(&self) -> Value {
        let agents: serde_json::Map<String, Value> = self
            .memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(a, (kb, n))| (a.clone(), json!({ "mb": kb / 1024, "processes": n })))
            .collect();
        let machine = crate::resources::memory().map(|m| {
            json!({ "total_mb": m.total_mb, "available_mb": m.available_mb, "critical": m.critical })
        });
        json!({ "agents": agents, "machine": machine })
    }

    /// Deliver what a committed change produced: wake mail waiters, push
    /// notifications and resume idle agents that got mail.
    fn after_commit(self: &Arc<Self>, mut store: MutexGuard<'_, Store>) {
        let fresh = store.take_new_messages();
        if fresh.is_empty() {
            return;
        }
        let resume = self.wake_idle(&mut store, &fresh);
        // Waking can itself send mail (budget notices): deliver that too.
        let more = store.take_new_messages();
        let fresh: Vec<Message> = fresh.into_iter().chain(more).collect();
        drop(store);
        self.mail.notify_all();
        for msg in fresh {
            if msg.to_agent == HUMAN
                && msg.kind.is_notable()
                && let Some(tx) = &self.notifier
            {
                let _ = tx.send(msg);
            }
        }
        let delay = Duration::from_secs(
            std::env::var("SWITCHBOARD_WAKE_DELAY_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_WAKE_DELAY_SECS),
        );
        for agent in resume {
            let shared = self.clone();
            thread::spawn(move || {
                thread::sleep(delay);
                let mail = shared
                    .waking
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&agent.name)
                    .unwrap_or_default();
                // Hand over the mail itself, read, so the agent acts on it
                // at once rather than spending calls fetching it.
                let unread = shared
                    .lock()
                    .new_mail(&agent.name, true)
                    .unwrap_or_default();
                let mail = if unread.is_empty() { mail } else { unread };
                shared.resume(&agent, &wake_prompt(&mail));
            });
        }
    }

    /// Resume an idle agent's session and wait on it, so the finished
    /// process is reaped rather than left as a zombie that looks alive.
    fn resume(&self, agent: &Agent, prompt: &str) {
        let mut child = match harness::resume(&self.home, agent, prompt) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("switchboard: could not resume {}: {e:#}", agent.name);
                return;
            }
        };
        let pid = i64::from(child.id());
        if let Err(e) = self.lock().set_agent_pid(&agent.name, Some(pid)) {
            eprintln!("switchboard: could not record pid for {}: {e}", agent.name);
        }
        let _ = child.wait();
    }

    /// Fail active agents whose harness process is gone.
    /// Drop state older than `days` (0 keeps everything). Best effort: a
    /// failure is logged and retried at the next interval.
    fn prune(&self, days: i64) {
        if days <= 0 {
            return;
        }
        match self.lock().prune(days) {
            Ok(p) if p.total() > 0 => eprintln!(
                "switchboard: pruned {} events, {} messages, {} receipts, {} leases older than {days}d",
                p.events, p.messages, p.receipts, p.leases
            ),
            Ok(_) => {}
            Err(e) => eprintln!("switchboard: prune failed: {e}"),
        }
    }

    /// The watchdog: fail agents whose process died, pause those the
    /// usage limit stopped, and resume paused agents once it resets.
    fn check_processes(self: &Arc<Self>) {
        let agents = match self.lock().agents() {
            Ok(agents) => agents,
            Err(e) => {
                eprintln!("switchboard: watchdog could not list agents: {e}");
                return;
            }
        };
        let now = unix_now();
        for a in &agents {
            match (a.status, a.pid) {
                (AgentStatus::Active, Some(pid)) if !process_alive(pid) => {
                    if let Some(until) = self.limited_until(&a.name, now) {
                        self.pause(&a.name, Some(pid), until);
                    } else if self.finished(&a.name) {
                        self.end(&a.name, pid);
                    } else {
                        self.fail(&a.name, pid);
                    }
                }
                // Stopped by the limit mid-turn, with its session ended
                // normally (the Stop hook ran): pause it too.
                (AgentStatus::Idle, _) if a.paused_until.is_none() => {
                    if let Some(until) = self.limited_until(&a.name, now) {
                        self.pause(&a.name, None, until);
                    }
                }
                _ => {}
            }
        }
        self.resume_paused(&agents, now);
    }

    /// Stop what agents left running once their session is over: dev
    /// servers, watchers, backgrounded tests. A process is stopped only if
    /// two passes in a row find it left over, so an agent being started or
    /// woken has time to record its new session; SIGTERM comes first, then
    /// SIGKILL a pass later. An agent's processes stay while it is working
    /// (attached to a terminal included), since it may still use them.
    fn watch_processes(self: &Arc<Self>) {
        let Ok(agents) = self.lock().agents() else {
            return;
        };
        let waking: Vec<String> = self
            .waking
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        let (me, my_group) = crate::procs::me();
        // Never the daemon or what it runs itself (git, spawn): it may have
        // been started from inside an agent and carry its environment.
        let table: Vec<crate::procs::Row> = crate::procs::table(&self.home)
            .into_iter()
            .filter(|r| r.pid != me && r.pgid != my_group)
            .collect();
        // Each recorded harness process that is running leads its session's
        // process group.
        let sessions: Vec<(String, i32)> = agents
            .iter()
            .filter_map(|a| {
                let pid = i32::try_from(a.pid?).ok()?;
                table
                    .iter()
                    .any(|r| r.pid == pid)
                    .then(|| (a.name.clone(), pid))
            })
            .collect();
        let mut owned = self.owned.lock().unwrap_or_else(PoisonError::into_inner);
        let known = owned.update(&table, &sessions);
        drop(owned);
        self.measure_memory(&known, &agents);
        let left: Vec<(&crate::procs::Row, String)> = known
            .into_iter()
            .filter(|(r, name)| match agents.iter().find(|a| &a.name == name) {
                Some(a) => {
                    a.status != AgentStatus::Active
                        && !waking.contains(name)
                        // Its session, still finishing after going idle.
                        && !sessions.iter().any(|(n, g)| n == name && *g == r.pgid)
                }
                // Cleaned up: whatever it left is left over too.
                None => true,
            })
            .collect();
        let mut seen = self
            .leftovers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        seen.retain(|pid, _| left.iter().any(|(r, _)| r.pid == *pid));
        for (r, agent) in &left {
            let passes = seen.entry(r.pid).or_insert(0);
            *passes = passes.saturating_add(1);
            match *passes {
                1 => {}
                2 => {
                    eprintln!(
                        "switchboard: stopping pid {} that {agent} left running: {}",
                        r.pid, r.command
                    );
                    crate::procs::signal(r.pid, false);
                }
                _ => crate::procs::signal(r.pid, true),
            }
        }
    }

    /// Record what each agent's processes use, and enforce
    /// `[resources] agent_memory_mb`: past it, the biggest of the agent's
    /// processes other than its harness gets SIGTERM, and SIGKILL a pass
    /// later if the agent is still over; the agent and the human are told.
    fn measure_memory(self: &Arc<Self>, known: &[(&crate::procs::Row, String)], agents: &[Agent]) {
        let mut use_by: HashMap<String, Vec<(&crate::procs::Row, u64)>> = HashMap::new();
        for (r, agent) in known {
            let kb = crate::resources::process_kb(r.pid, r.rss_kb);
            use_by.entry(agent.clone()).or_default().push((r, kb));
        }
        *self.memory.lock().unwrap_or_else(PoisonError::into_inner) = use_by
            .iter()
            .map(|(a, ps)| (a.clone(), (ps.iter().map(|(_, kb)| kb).sum(), ps.len())))
            .collect();
        let limit = self
            .repo
            .as_ref()
            .and_then(|r| Config::load(r).ok())
            .and_then(|c| c.resources.agent_memory_mb);
        let mut over = self
            .over_limit
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(limit_mb) = limit else {
            over.clear();
            return;
        };
        let mut stopping = HashMap::new();
        for (agent, ps) in &use_by {
            let total_kb: u64 = ps.iter().map(|(_, kb)| kb).sum();
            if total_kb <= limit_mb * 1024 {
                continue;
            }
            let harness = agents.iter().find(|a| &a.name == agent).and_then(|a| a.pid);
            // The biggest process that is neither the agent itself nor
            // switchboard's own (its MCP server, hooks).
            let Some((r, kb)) = ps
                .iter()
                .filter(|(r, _)| {
                    Some(i64::from(r.pid)) != harness
                        && !r
                            .command
                            .split(' ')
                            .next()
                            .unwrap_or("")
                            .ends_with("switchboard")
                })
                .max_by_key(|(_, kb)| *kb)
            else {
                continue;
            };
            let passes = over.get(&r.pid).copied().unwrap_or(0).saturating_add(1);
            stopping.insert(r.pid, passes);
            if passes > 1 {
                crate::procs::signal(r.pid, true);
                continue;
            }
            eprintln!(
                "switchboard: {agent} uses {} MB, over its {limit_mb} MB limit; stopping pid {} ({} MB): {}",
                total_kb / 1024,
                r.pid,
                kb / 1024,
                r.command
            );
            crate::procs::signal(r.pid, false);
            let command: String = r
                .command
                .split(" SWITCHBOARD_")
                .next()
                .unwrap_or("")
                .chars()
                .take(60)
                .collect();
            let body = format!(
                "Everything {agent} runs used {} MB together, over this project's limit of \
                 {limit_mb} MB per agent ([resources] agent_memory_mb in .switchboard.toml). \
                 switchboard stopped its biggest process, pid {} using {} MB: `{command}`. \
                 Run it again with less memory, for example fewer parallel jobs or test workers.",
                total_kb / 1024,
                r.pid,
                kb / 1024,
            );
            let mut store = self.lock();
            for to in [agent.as_str(), HUMAN] {
                let notice = SendArgs {
                    to: to.to_owned(),
                    subject: format!("stopped a process of {agent}: over its memory limit"),
                    body: body.clone(),
                    kind: Kind::Blocked,
                    ..Default::default()
                };
                if let Err(e) = store.send(SYSTEM, notice) {
                    eprintln!("switchboard: could not report it: {e}");
                }
            }
            self.after_commit(store);
        }
        *over = stopping;
    }

    /// Whether nothing needs the daemon: no connection or request for
    /// `after`, no agent working or paused, none about to start or wake, no
    /// queued task ready to start and no leftover process still to stop.
    fn idle(&self, after: Duration) -> bool {
        let quiet = self.connections.load(Ordering::SeqCst) == 0
            && self
                .last_request
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .elapsed()
                >= after;
        fn empty<K, V>(m: &Mutex<HashMap<K, V>>) -> bool {
            m.lock().unwrap_or_else(PoisonError::into_inner).is_empty()
        }
        if !quiet || !empty(&self.waking) || !empty(&self.launching) || !empty(&self.leftovers) {
            return false;
        }
        let store = self.lock();
        let Ok(agents) = store.agents() else {
            return false;
        };
        if agents
            .iter()
            .any(|a| a.status == AgentStatus::Active || a.paused_until.is_some())
        {
            return false;
        }
        self.repo.is_none() || store.queued_ready().is_ok_and(|r| r.is_empty())
    }

    /// Whether `agent`'s latest run ended with a successful result.
    fn finished(&self, agent: &str) -> bool {
        self.meter
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .usage(&harness::log_path(&self.home, agent))
            .finished
    }

    fn end(&self, name: &str, pid: i64) {
        match self.lock().end_agent(name, pid) {
            Ok(true) => eprintln!("switchboard: {name}'s session ended; now idle"),
            Ok(false) => {}
            Err(e) => eprintln!("switchboard: watchdog could not idle {name}: {e}"),
        }
    }

    fn fail(self: &Arc<Self>, name: &str, pid: i64) {
        let note = format!("Log: {}", harness::log_path(&self.home, name).display());
        let mut store = self.lock();
        match store.fail_agent(name, pid, &note) {
            Ok(true) => {
                eprintln!("switchboard: {name} (pid {pid}) died; marked failed");
                self.after_commit(store);
            }
            Ok(false) => {}
            Err(e) => eprintln!("switchboard: watchdog could not fail {name}: {e}"),
        }
    }

    /// When the usage limit that stopped `agent` lifts, if its latest
    /// request was refused for it.
    fn limited_until(&self, agent: &str, now: i64) -> Option<i64> {
        let log = harness::log_path(&self.home, agent);
        let usage = self
            .meter
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .usage(&log);
        usage.limit?.blocked_until(now)
    }

    fn pause(self: &Arc<Self>, name: &str, pid: Option<i64>, until: i64) {
        let mut store = self.lock();
        match store.pause_agent(name, pid, until) {
            Ok(true) => {
                eprintln!("switchboard: {name} hit the usage limit; paused until {until}");
                // One notice per reset, however many agents it stops.
                let notice = SendArgs {
                    to: HUMAN.to_owned(),
                    subject: format!(
                        "usage limit reached: agents paused until {}",
                        switchboard_core::utc_hhmm(until)
                    ),
                    body: "Your plan's usage limit stopped an agent. Agents it stops pause \
                           instead of failing, keep their tasks, and resume on their own \
                           after the reset; no new agents start until then. \
                           `switchboard status` shows which are paused."
                        .to_owned(),
                    kind: Kind::Info,
                    idempotency_key: Some(format!("limit:{until}")),
                    ..Default::default()
                };
                if let Err(e) = store.send(name, notice) {
                    eprintln!("switchboard: could not report the limit: {e}");
                }
                self.after_commit(store);
            }
            Ok(false) => {}
            Err(e) => eprintln!("switchboard: could not pause {name}: {e}"),
        }
    }

    /// Resume agents whose pause is over, a few seconds apart.
    fn resume_paused(self: &Arc<Self>, agents: &[Agent], now: i64) {
        let due: Vec<&Agent> = agents
            .iter()
            .filter(|a| a.status == AgentStatus::Idle)
            .filter(|a| a.paused_until.is_some_and(|t| t <= now))
            .collect();
        for (i, a) in due.into_iter().enumerate() {
            let mut store = self.lock();
            if let Some(notice) = self.over_budget(&a.name) {
                let _ = store.send(&a.name, notice);
                self.after_commit(store);
                continue;
            }
            if store.wake(&a.name).is_err() {
                continue;
            }
            drop(store);
            eprintln!("switchboard: the usage limit reset; resuming {}", a.name);
            let shared = self.clone();
            let agent = a.clone();
            thread::spawn(move || {
                thread::sleep(RESUME_STAGGER * i as u32);
                shared.resume(
                    &agent,
                    "switchboard: your plan's usage limit has reset. Continue the task you \
                     were working on when it stopped; do not redo work that is already done. \
                     Check `inbox` for mail that arrived meanwhile.",
                );
            });
        }
    }

    /// Some agent is paused for the usage limit. Until all have resumed,
    /// nothing new starts: they hold claimed tasks and go first.
    fn limit_in_force(agents: &[Agent]) -> bool {
        agents.iter().any(|a| a.paused_until.is_some())
    }

    /// Start agents on queued tasks that are ready, keeping at most
    /// `max_agents` working. Each start runs `switchboard spawn`, as a human
    /// would; one that fails takes its task off the queue and says why.
    fn schedule(self: &Arc<Self>, repo: &Path) {
        let stagger = std::env::var("SWITCHBOARD_START_STAGGER_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map_or(START_STAGGER, Duration::from_secs);
        let Ok(config) = Config::load(repo) else {
            return;
        };
        let (working, ready) = {
            let store = self.lock();
            let Ok(agents) = store.agents() else {
                return;
            };
            // Out of usage, or paused agents still to resume first.
            if Self::limit_in_force(&agents) {
                return;
            }
            let working = agents
                .iter()
                .filter(|a| a.status == AgentStatus::Active)
                .count();
            (working, store.queued_ready().unwrap_or_default())
        };
        let ready = self.drop_failing(ready);
        let mut launching = self
            .launching
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let open: std::collections::HashSet<i64> = ready.iter().map(|t| t.id).collect();
        // Started agents count until their claim shows (the task is no
        // longer ready) or the grace period passes.
        launching.retain(|id, at| open.contains(id) && at.elapsed() < LAUNCH_GRACE);
        let slots = config
            .max_agents()
            .saturating_sub(working + launching.len());
        let start: Vec<i64> = ready
            .iter()
            .map(|t| t.id)
            .filter(|id| !launching.contains_key(id))
            .take(slots)
            .collect();
        if !start.is_empty() && !self.room_for_agents(&config) {
            return;
        }
        for (i, id) in start.into_iter().enumerate() {
            launching.insert(id, Instant::now());
            let shared = self.clone();
            let repo = repo.to_owned();
            thread::spawn(move || {
                thread::sleep(stagger * i as u32);
                shared.start(&repo, id);
            });
        }
    }

    /// Whether there is memory for another agent. While there is not, the
    /// human hears once why agents wait, and once more when they go on.
    fn room_for_agents(self: &Arc<Self>, config: &Config) -> bool {
        let why = crate::resources::memory().and_then(|m| m.too_low(config.min_free_mb()));
        let mut held = self
            .memory_held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if why.is_some() == *held {
            return why.is_none();
        }
        *held = why.is_some();
        let (subject, body) = match &why {
            Some(why) => (
                "agents waiting: memory is low".to_owned(),
                format!(
                    "No new agent starts while {why}. Queued tasks start on their own once \
                     memory frees up. `[resources] min_free_mb` in .switchboard.toml sets \
                     the floor."
                ),
            ),
            None => (
                "memory freed up: agents starting again".to_owned(),
                "Queued tasks are starting again.".to_owned(),
            ),
        };
        eprintln!("switchboard: {subject}");
        let mut store = self.lock();
        let notice = SendArgs {
            to: HUMAN.to_owned(),
            subject,
            body,
            kind: Kind::Info,
            ..Default::default()
        };
        if let Err(e) = store.send(SYSTEM, notice) {
            eprintln!("switchboard: could not report it: {e}");
        }
        self.after_commit(store);
        why.is_none()
    }

    /// `ready` without tasks whose agents keep failing: those go off the
    /// queue, and the human is told, rather than starting agent after agent.
    fn drop_failing(
        self: &Arc<Self>,
        ready: Vec<switchboard_core::model::Task>,
    ) -> Vec<switchboard_core::model::Task> {
        let max = std::env::var("SWITCHBOARD_MAX_FAILURES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_MAX_FAILURES);
        let mut store = self.lock();
        let (keep, drop): (Vec<_>, Vec<_>) = ready
            .into_iter()
            .partition(|t| store.task_failures(t.id).unwrap_or(0) < max);
        for t in &drop {
            let _ = store.unqueue(t.id);
            let notice = SendArgs {
                to: HUMAN.to_owned(),
                subject: format!("#{} failed {max} times; off the queue", t.id),
                body: format!(
                    "Agents working on #{} \"{}\" stopped unexpectedly {max} times, so no more \
                     are started on it. Their logs are in `switchboard logs`. When the cause is \
                     fixed, `switchboard task queue {}` queues it again.",
                    t.id, t.title, t.id
                ),
                kind: Kind::Failed,
                ..Default::default()
            };
            if let Err(e) = store.send(SYSTEM, notice) {
                eprintln!("switchboard: could not report #{}: {e}", t.id);
            }
        }
        if !drop.is_empty() {
            self.after_commit(store);
        }
        keep
    }

    fn start(self: &Arc<Self>, repo: &Path, id: i64) {
        let out = std::env::current_exe().and_then(|exe| {
            Command::new(exe)
                .args(["spawn", &id.to_string()])
                .current_dir(repo)
                .env("SWITCHBOARD_HOME", &self.home)
                .env_remove("SWITCHBOARD_AGENT")
                .stdin(Stdio::null())
                .output()
        });
        let why = match out {
            Ok(o) if o.status.success() => {
                eprintln!("switchboard: scheduled an agent on #{id}");
                return;
            }
            Ok(o) => String::from_utf8_lossy(&o.stderr).trim().to_owned(),
            Err(e) => e.to_string(),
        };
        eprintln!("switchboard: could not start an agent on #{id}: {why}");
        let mut store = self.lock();
        let _ = store.unqueue(id);
        let notice = SendArgs {
            to: HUMAN.to_owned(),
            subject: format!("could not start an agent on #{id}"),
            body: format!("{why}\nThe task is off the queue; `switchboard spawn {id}` retries it."),
            kind: Kind::Failed,
            ..Default::default()
        };
        if let Err(e) = store.send(SYSTEM, notice) {
            eprintln!("switchboard: could not report it: {e}");
        }
        self.after_commit(store);
    }

    /// The notice for the human if `agent` has spent its budget
    /// (`[budget] per_agent_usd`), None while it may go on working.
    fn over_budget(&self, agent: &str) -> Option<SendArgs> {
        let budget = Config::load(self.repo.as_ref()?).ok()?.budget;
        if budget.per_agent_usd.is_none() && budget.per_agent_tokens.is_none() {
            return None;
        }
        let used = self
            .meter
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .usage(&harness::log_path(&self.home, agent));
        let (cap, key, setting) = match (budget.per_agent_tokens, budget.per_agent_usd) {
            (Some(t), _) if used.tokens.total() >= t => (
                format!("{} token", crate::activity::short_count(t)),
                format!("tokens:{t}"),
                "per_agent_tokens",
            ),
            (_, Some(usd)) if used.usd >= usd => {
                (format!("${usd:.2}"), format!("{usd}"), "per_agent_usd")
            }
            _ => return None,
        };
        Some(SendArgs {
            to: HUMAN.to_owned(),
            subject: format!("{agent} reached its {cap} budget"),
            body: format!(
                "{agent} has used {} tokens (~${:.2} at API prices) over {} runs, so it is \
                 not resumed. To let it go on, raise [budget] {setting} in \
                 .switchboard.toml and send it a message, or `switchboard attach {agent}` to \
                 take over yourself.",
                crate::activity::short_count(used.tokens.total()),
                used.usd,
                used.runs
            ),
            kind: Kind::Blocked,
            idempotency_key: Some(format!("budget:{agent}:{key}")),
            ..Default::default()
        })
    }

    /// Tell agents whose work collides, and the human when committed work
    /// will conflict. Each finding is reported once (see `Finding::messages`).
    fn check_conflicts(self: &Arc<Self>, repo: &Path) {
        let agents = match self.lock().agents() {
            Ok(a) => a,
            Err(e) => {
                eprintln!("switchboard: conflict check could not list agents: {e}");
                return;
            }
        };
        let working = |s: AgentStatus| matches!(s, AgentStatus::Active | AgentStatus::Idle);
        let work: Vec<Work> = agents
            .iter()
            .filter(|a| working(a.status))
            .filter_map(|a| {
                let worktree = PathBuf::from(a.worktree_path.as_deref()?);
                let branch = a.branch.clone()?;
                worktree.is_dir().then(|| Work {
                    agent: a.name.clone(),
                    branch,
                    worktree,
                })
            })
            .collect();
        if work.len() < 2 {
            return;
        }
        let config = Config::load(repo).unwrap_or_default();
        for finding in conflicts::scan(repo, &work, |f| config.is_shared(f)) {
            let mut store = self.lock();
            for (from, msg) in finding.messages() {
                if let Err(e) = store.send(&from, msg) {
                    eprintln!("switchboard: could not report a conflict: {e}");
                }
            }
            self.after_commit(store);
        }
    }

    /// Block until `agent` has mail it has not seen, or the timeout passes.
    /// Returns that mail, marked read (the Stop hook shows it in full).
    fn wait_mail(self: &Arc<Self>, agent: &str, timeout_secs: u64) -> CoreResult<Value> {
        // Over budget: let the session end now instead of handing it more work.
        if let Some(notice) = self.over_budget(agent) {
            let mut store = self.lock();
            store.touch_agent(agent)?;
            store.send(agent, notice)?;
            self.after_commit(store);
            return Ok(json!([]));
        }
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let mut store = self.lock();
        store.touch_agent(agent)?;
        let finished = store
            .agent(agent)
            .is_ok_and(|a| matches!(a.status, AgentStatus::Done | AgentStatus::Failed));
        while !finished && !store.has_new_mail(agent)? {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            store = self
                .mail
                .wait_timeout(store, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        Ok(serde_json::to_value(store.new_mail(agent, true)?)?)
    }

    /// Agents whose session ended while waiting (status `idle`) are resumed
    /// when mail that needs them arrives (see `wakes`). Marks them active so
    /// each resumes once; mail arriving before the resume joins it. Returns
    /// the agents to resume.
    fn wake_idle(&self, store: &mut Store, fresh: &[Message]) -> Vec<Agent> {
        let mut waking = self.waking.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out = Vec::new();
        for msg in fresh {
            if let Some(batch) = waking.get_mut(&msg.to_agent) {
                batch.push(msg.clone());
                continue;
            }
            if !wakes(msg) {
                continue;
            }
            let Ok(agent) = store.agent(&msg.to_agent) else {
                continue;
            };
            // A paused agent reads its mail when the limit resets.
            if agent.status != AgentStatus::Idle
                || agent.session_id.is_none()
                || agent.paused_until.is_some()
            {
                continue;
            }
            if let Some(notice) = self.over_budget(&agent.name) {
                // Leave it idle; the human decides. Sent once per budget.
                if let Err(e) = store.send(&agent.name, notice) {
                    eprintln!("switchboard: could not send a budget notice: {e}");
                }
                continue;
            }
            if store.wake(&agent.name).is_ok() {
                waking.insert(agent.name.clone(), vec![msg.clone()]);
                out.push(agent);
            }
        }
        out
    }
}

/// Whether `msg` is worth resuming an idle agent for. Plain `info` from
/// another agent is not: it is read when the agent next works.
fn wakes(msg: &Message) -> bool {
    msg.from_agent == HUMAN || msg.ack_required || msg.kind != Kind::Info
}

/// What a woken agent is told: the mail it was woken for.
fn wake_prompt(mail: &[Message]) -> String {
    crate::hooks::mail_in_full("switchboard: new mail for you. Handle it.\n", mail)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Whether `pid` is a live process. If the check itself can't run, assume
/// alive: a missed failure is better than failing a working agent.
fn process_alive(pid: i64) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_or(true, |s| s.success())
}
