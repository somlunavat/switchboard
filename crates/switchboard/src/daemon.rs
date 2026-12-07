//! The daemon: sole owner of the database. Serves newline-delimited JSON
//! requests on a Unix socket, one thread per connection.

use std::fs::{self, File, TryLockError};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use switchboard_core::api::{Request, Response, dispatch};
use switchboard_core::model::{AgentStatus, Message, SetStatusArgs};
use switchboard_core::{HUMAN, Result as CoreResult, Store};

use crate::{harness, notify, paths};

/// The Stop hook may wait at most this long in one request.
const MAX_WAIT_SECS: u64 = 3600;

struct Shared {
    home: PathBuf,
    store: Mutex<Store>,
    /// Signalled whenever mail is committed; paired with `store`.
    mail: Condvar,
    notifier: Option<Sender<Message>>,
}

/// Run the daemon in the foreground. Returns immediately if another daemon
/// already owns `home`.
pub fn run(home: &Path) -> Result<()> {
    fs::create_dir_all(home)?;
    fs::set_permissions(home, fs::Permissions::from_mode(0o700))?;
    let lock = File::create(home.join("switchboard.lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            eprintln!(
                "switchboard: a daemon is already running for {}",
                home.display()
            );
            return Ok(());
        }
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }

    let store = Store::open(&home.join("switchboard.db")).context("failed to open the database")?;
    let sock = paths::socket(home);
    let _ = fs::remove_file(&sock);
    let listener =
        UnixListener::bind(&sock).with_context(|| format!("failed to bind {}", sock.display()))?;
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))?;
    eprintln!("switchboard: listening on {}", sock.display());

    let shared = Arc::new(Shared {
        home: home.to_owned(),
        store: Mutex::new(store),
        mail: Condvar::new(),
        notifier: notify::start(),
    });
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

fn serve(shared: &Shared, stream: UnixStream) -> Result<()> {
    let reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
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

    fn handle(&self, req: Request) -> CoreResult<Value> {
        if req.op == "wait_mail" {
            let a: WaitArgs = serde_json::from_value(req.args)?;
            return self.wait_mail(&req.agent, a.timeout_secs.min(MAX_WAIT_SECS));
        }
        let mut store = self.lock();
        let result = dispatch(&mut store, &req.agent, &req.op, req.args);
        let fresh = store.take_new_messages();
        if fresh.is_empty() {
            return result;
        }
        let resume = self.wake_idle(&mut store, &fresh);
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
        for (agent, prompt) in resume {
            let home = self.home.clone();
            thread::spawn(move || {
                if let Err(e) = harness::resume(&home, &agent, &prompt) {
                    eprintln!("switchboard: could not resume {}: {e:#}", agent.name);
                }
            });
        }
        result
    }

    /// Block until `agent` has mail it has not seen, or the timeout passes.
    /// Returns that mail, marked read (the Stop hook shows it in full).
    fn wait_mail(&self, agent: &str, timeout_secs: u64) -> CoreResult<Value> {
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
    /// when direct mail arrives. Marks them active so each resumes once.
    fn wake_idle(
        &self,
        store: &mut Store,
        fresh: &[Message],
    ) -> Vec<(switchboard_core::model::Agent, String)> {
        let mut out = Vec::new();
        for msg in fresh {
            let Ok(agent) = store.agent(&msg.to_agent) else {
                continue;
            };
            if agent.status != AgentStatus::Idle || agent.session_id.is_none() {
                continue;
            }
            let woke = store.set_agent_status(
                &agent.name,
                SetStatusArgs {
                    status: AgentStatus::Active,
                    session_id: None,
                },
            );
            if woke.is_ok() {
                let prompt = format!(
                    "switchboard: new mail #{} from `{}`: \"{}\". Call `inbox` and handle it.",
                    msg.id, msg.from_agent, msg.subject
                );
                out.push((agent, prompt));
            }
        }
        out
    }
}
