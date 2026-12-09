//! The SQLite store. One connection, owned by the daemon; every change runs
//! in a transaction and appends to the event log in that same transaction.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};

use crate::glob::{self, Resource};
use crate::model::*;
use crate::{Error, HUMAN, MAX_BODY_CHARS, Result, schema};

const DEFAULT_LEASE_SECS: i64 = 30 * 60;
const MAX_LEASE_SECS: i64 = 24 * 60 * 60;
const PREVIEW_CHARS: usize = 120;

const TASK_SELECT: &str = "SELECT t.id, t.created_at, t.updated_at, t.title, t.body, t.status, \
     t.assignee, t.parent_id, t.discovered_from, t.branch, t.filed_by, \
     (SELECT group_concat(d.depends_on) FROM task_deps d WHERE d.task_id = t.id) \
     FROM tasks t";

/// An open task whose dependencies are all done.
const READY: &str = "t.status = 'open' AND NOT EXISTS (SELECT 1 FROM task_deps d \
     JOIN tasks dt ON dt.id = d.depends_on WHERE d.task_id = t.id AND dt.status <> 'done')";

const MSG_COLS: &str = "m.id, m.created_at, m.thread_id, m.from_agent, m.to_agent, m.kind, \
     m.subject, m.body, m.refs, m.ack_required";

/// Mail addressed to `?1`: direct, or a topic broadcast sent by someone else
/// after `?1` joined.
const VISIBLE: &str = "(m.to_agent = ?1 OR (m.to_agent LIKE 'topic:%' AND m.from_agent <> ?1 \
     AND m.created_at >= COALESCE((SELECT created_at FROM agents WHERE name = ?1), 0)))";

const AGENT_SELECT: &str = "SELECT id, created_at, name, harness, worktree_path, branch, \
     session_id, status, last_seen_at, pid, paused_until FROM agents";

const LEASE_SELECT: &str =
    "SELECT id, created_at, resource, holder, exclusive, expires_at FROM leases";

pub struct Store {
    conn: Connection,
    clock: Box<dyn Fn() -> i64 + Send>,
    new_messages: Vec<Message>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;")?;
        schema::migrate(&conn)?;
        Ok(Self {
            conn,
            clock: Box::new(unix_now),
            new_messages: Vec::new(),
        })
    }

    /// Replace the clock (tests use this to expire leases).
    pub fn set_clock(&mut self, clock: impl Fn() -> i64 + Send + 'static) {
        self.clock = Box::new(clock);
    }

    pub fn now(&self) -> i64 {
        (self.clock)()
    }

    /// Messages committed since the last call, for wakeups and notifications.
    pub fn take_new_messages(&mut self) -> Vec<Message> {
        std::mem::take(&mut self.new_messages)
    }

    // ---- agents ------------------------------------------------------------

    /// Register `name` on first contact and keep `last_seen_at` fresh.
    pub fn touch_agent(&mut self, name: &str) -> Result<()> {
        validate_agent_name(name)?;
        if name == HUMAN {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO agents (created_at, name, harness, status, last_seen_at) \
             VALUES (?1, ?2, 'mcp', 'active', ?1) \
             ON CONFLICT(name) DO UPDATE SET last_seen_at = excluded.last_seen_at \
             WHERE agents.last_seen_at < excluded.last_seen_at",
            params![self.now(), name],
        )?;
        Ok(())
    }

    pub fn agent(&self, name: &str) -> Result<Agent> {
        find_agent(&self.conn, name)?
            .ok_or_else(|| Error::NotFound(format!("no agent named `{name}`")))
    }

    pub fn agents(&self) -> Result<Vec<Agent>> {
        let mut stmt = self.conn.prepare(&format!(
            "{AGENT_SELECT} WHERE reaped_at IS NULL ORDER BY id"
        ))?;
        let rows = stmt.query_map([], agent_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_agent_status(&mut self, name: &str, a: SetStatusArgs) -> Result<Agent> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "UPDATE agents SET status = ?2, session_id = COALESCE(?3, session_id), \
             last_seen_at = ?4 WHERE name = ?1",
            params![name, a.status, a.session_id, now],
        )?;
        if n == 0 {
            return Err(Error::NotFound(format!("no agent named `{name}`")));
        }
        event(
            &tx,
            now,
            name,
            "agent.status",
            json!({ "status": a.status }),
        )?;
        tx.commit()?;
        self.agent(name)
    }

    /// Record (or clear) the harness process an agent runs in.
    pub fn set_agent_pid(&mut self, name: &str, pid: Option<i64>) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE agents SET pid = ?2 WHERE name = ?1",
            params![name, pid],
        )?;
        if n == 0 {
            return Err(Error::NotFound(format!("no agent named `{name}`")));
        }
        Ok(())
    }

    /// The human takes over `name`'s session in a terminal. The agent counts
    /// as active with no process to watch, so stopping its headless run is
    /// not taken for a crash, and mail is not resumed headlessly meanwhile.
    /// Returns the headless process to stop, if one is running.
    pub fn attach_agent(&mut self, name: &str) -> Result<Option<i64>> {
        let a = self.agent(name)?;
        if a.session_id.is_none() || a.worktree_path.is_none() {
            return Err(Error::Invalid(format!(
                "`{name}` has no session to attach to yet"
            )));
        }
        if matches!(a.status, AgentStatus::Done | AgentStatus::Failed) {
            return Err(Error::Invalid(format!(
                "`{name}` is {}; nothing to attach to",
                a.status
            )));
        }
        let now = self.now();
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE agents SET status = 'active', pid = NULL WHERE name = ?1",
            [name],
        )?;
        event(&tx, now, HUMAN, "agent.attached", json!({ "agent": name }))?;
        tx.commit()?;
        Ok(a.pid)
    }

    /// The human's terminal session on `name` ended: back to idle, so mail
    /// resumes it headlessly again.
    pub fn detach_agent(&mut self, name: &str) -> Result<()> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "UPDATE agents SET status = 'idle' WHERE name = ?1 AND status = 'active' AND pid IS NULL",
            [name],
        )?;
        if n > 0 {
            event(&tx, now, HUMAN, "agent.detached", json!({ "agent": name }))?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Mark the agents ready to resume as active again, forgetting their old
    /// process so the watchdog does not mistake it for a crash.
    pub fn wake(&mut self, name: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE agents SET status = 'active', pid = NULL, paused_until = NULL WHERE name = ?1",
            [name],
        )?;
        Ok(())
    }

    /// The plan's usage limit stopped `name`: idle until `until`, when the
    /// daemon resumes it. Its tasks stay claimed, but its leases go, so
    /// others are not blocked for hours. `pid` is the process that stopped
    /// (None for an agent already idle). Returns false if there was
    /// nothing to change.
    pub fn pause_agent(&mut self, name: &str, pid: Option<i64>, until: i64) -> Result<bool> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "UPDATE agents SET status = 'idle', pid = NULL, paused_until = ?3 \
             WHERE name = ?1 AND paused_until IS NULL AND session_id IS NOT NULL \
             AND ((status = 'active' AND pid = ?2) OR (status = 'idle' AND ?2 IS NULL))",
            params![name, pid, until],
        )?;
        if n == 0 {
            return Ok(false);
        }
        let released = tx.execute("DELETE FROM leases WHERE holder = ?1", [name])?;
        event(
            &tx,
            now,
            name,
            "agent.paused",
            json!({ "until": until, "released": released }),
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// How many agents have failed while holding task `id`.
    pub fn task_failures(&self, id: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM events WHERE kind = 'agent.failed' \
             AND EXISTS (SELECT 1 FROM json_each(data, '$.reopened') WHERE value = ?1)",
            [id],
            |r| r.get(0),
        )?)
    }

    /// An agent's session ended normally but its Stop hook did not mark it
    /// idle (the hook was cut short, e.g. by its timeout). Mark it idle, so
    /// mail resumes it, with its task and leases as they were. Returns
    /// false if the agent is no longer active with that process.
    pub fn end_agent(&mut self, name: &str, pid: i64) -> Result<bool> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "UPDATE agents SET status = 'idle', pid = NULL \
             WHERE name = ?1 AND pid = ?2 AND status = 'active'",
            params![name, pid],
        )?;
        if n > 0 {
            event(&tx, now, name, "agent.ended", json!({ "pid": pid }))?;
        }
        tx.commit()?;
        Ok(n > 0)
    }

    /// An agent's process died while it was working: mark it failed, free
    /// its leases, reopen its tasks and tell the human. `note` adds context
    /// (e.g. where its log is). Returns false if the agent is no longer
    /// active with that process (nothing to do).
    pub fn fail_agent(&mut self, name: &str, pid: i64, note: &str) -> Result<bool> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "UPDATE agents SET status = 'failed' \
             WHERE name = ?1 AND pid = ?2 AND status = 'active'",
            params![name, pid],
        )?;
        if n == 0 {
            return Ok(false);
        }
        let released = tx.execute("DELETE FROM leases WHERE holder = ?1", [name])?;
        let tasks = claimed_by(&tx, name)?;
        tx.execute(
            "UPDATE tasks SET status = 'open', assignee = NULL, updated_at = ?2 \
             WHERE assignee = ?1 AND status = 'claimed'",
            params![name, now],
        )?;
        let reopened = if tasks.is_empty() {
            "It held no task.".to_owned()
        } else {
            let list: Vec<String> = tasks
                .iter()
                .map(|t| format!("#{} {}", t.id, t.title))
                .collect();
            format!("Reopened: {}.", list.join("; "))
        };
        let args = SendArgs {
            to: HUMAN.to_owned(),
            subject: format!("{name} stopped unexpectedly"),
            body: format!(
                "The harness process ({pid}) exited while {name} was working. \
                 Released {released} lease(s). {reopened} {note}"
            )
            .trim_end()
            .to_owned(),
            kind: Kind::Failed,
            ..Default::default()
        };
        let (msg, _) = send_tx(&tx, now, name, &args, None)?;
        event(
            &tx,
            now,
            name,
            "agent.failed",
            json!({ "pid": pid, "released": released, "reopened": tasks.iter().map(|t| t.id).collect::<Vec<_>>() }),
        )?;
        tx.commit()?;
        self.new_messages.push(msg);
        Ok(true)
    }

    /// Retire a finished agent once its worktree is cleaned up: one that is
    /// not active and holds no claimed task. Agents that finish usually sit
    /// idle, waiting for mail, rather than `done`. The row stays, so the name
    /// is never reused and history still resolves.
    pub fn reap_agent(&mut self, name: &str) -> Result<()> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let a = find_agent(&tx, name)?
            .ok_or_else(|| Error::NotFound(format!("no agent named `{name}`")))?;
        let reaped: Option<i64> = tx.query_row(
            "SELECT reaped_at FROM agents WHERE name = ?1",
            [name],
            |r| r.get(0),
        )?;
        if reaped.is_some() {
            return Err(Error::Conflict(format!("{name} was already reaped")));
        }
        if a.status == AgentStatus::Active {
            return Err(Error::Conflict(format!("{name} is still active")));
        }
        let busy = claimed_by(&tx, name)?;
        if !busy.is_empty() {
            let ids: Vec<String> = busy.iter().map(|t| format!("#{}", t.id)).collect();
            return Err(Error::Conflict(format!(
                "{name} still holds {}; it is waiting, not finished",
                ids.join(", ")
            )));
        }
        tx.execute(
            "UPDATE agents SET reaped_at = ?2 WHERE name = ?1",
            params![name, now],
        )?;
        event(&tx, now, HUMAN, "agent.reaped", json!({ "agent": name }))?;
        tx.commit()?;
        Ok(())
    }

    /// Register a new agent for `spawn` and claim its task, atomically.
    pub fn spawn_prepare(&mut self, a: SpawnArgs) -> Result<(Agent, Task)> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let name = match a.name {
            Some(n) => n,
            None => next_agent_name(&tx)?,
        };
        validate_agent_name(&name)?;
        if name == HUMAN || find_agent(&tx, &name)?.is_some() {
            return Err(Error::Conflict(format!(
                "agent `{name}` already exists; pick another --name"
            )));
        }
        let branch = format!("switchboard/{name}");
        let worktree = Path::new(&a.worktree_root).join(&name);
        tx.execute(
            "INSERT INTO agents (created_at, name, harness, worktree_path, branch, status, \
             last_seen_at) VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?1)",
            params![now, name, a.harness, worktree.to_string_lossy(), branch],
        )?;
        let task = claim_tx(&tx, now, &name, a.task_id)?;
        event(
            &tx,
            now,
            HUMAN,
            "agent.spawned",
            json!({ "agent": name, "task": task.id, "branch": branch }),
        )?;
        tx.commit()?;
        Ok((self.agent(&name)?, task))
    }

    /// Undo `spawn_prepare` when the worktree or harness could not start.
    pub fn spawn_abort(&mut self, name: &str) -> Result<()> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE tasks SET status = 'open', assignee = NULL, updated_at = ?2 \
             WHERE assignee = ?1 AND status = 'claimed'",
            params![name, now],
        )?;
        tx.execute("DELETE FROM agents WHERE name = ?1", [name])?;
        event(
            &tx,
            now,
            HUMAN,
            "agent.spawn_aborted",
            json!({ "agent": name }),
        )?;
        tx.commit()?;
        Ok(())
    }

    // ---- mail --------------------------------------------------------------

    pub fn send(&mut self, from: &str, a: SendArgs) -> Result<Message> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        validate_mail(&tx, from, &a)?;
        let (msg, fresh) = send_tx(&tx, now, from, &a, None)?;
        tx.commit()?;
        if fresh {
            self.new_messages.push(msg.clone());
        }
        Ok(msg)
    }

    /// Reply in the thread of message `a.id`, to its sender.
    pub fn reply(&mut self, from: &str, a: ReplyArgs) -> Result<Message> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let orig = visible_message(&tx, from, a.id)?;
        let to = if orig.from_agent == from {
            orig.to_agent
        } else {
            orig.from_agent
        };
        let subject = if orig.subject.starts_with("Re: ") {
            orig.subject
        } else {
            format!("Re: {}", orig.subject)
        };
        let args = SendArgs {
            to,
            subject,
            body: a.body,
            kind: a.kind,
            refs: a.refs,
            ack_required: a.ack_required,
            idempotency_key: a.idempotency_key,
        };
        validate_mail(&tx, from, &args)?;
        let (msg, fresh) = send_tx(&tx, now, from, &args, Some(orig.thread_id))?;
        tx.commit()?;
        if fresh {
            self.new_messages.push(msg.clone());
        }
        Ok(msg)
    }

    /// Unread mail plus read mail still waiting for an ack. Marks it
    /// delivered, or read when the caller shows it in full (the human CLI).
    /// Unacked mail stays listed either way.
    pub fn inbox(&mut self, agent: &str, mark_read: bool) -> Result<Vec<InboxEntry>> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let entries = inbox_query(&tx, agent)?;
        for e in &entries {
            receipt(&tx, now, e.id, agent, mark_read, false)?;
        }
        tx.commit()?;
        Ok(entries)
    }

    pub fn read(&mut self, agent: &str, id: i64) -> Result<Message> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let msg = visible_message(&tx, agent, id)?;
        if msg.from_agent != agent {
            receipt(&tx, now, id, agent, true, false)?;
        }
        tx.commit()?;
        Ok(msg)
    }

    pub fn ack(&mut self, agent: &str, id: i64) -> Result<Value> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let msg = visible_message(&tx, agent, id)?;
        if msg.from_agent == agent {
            return Err(Error::Invalid(format!(
                "message #{id} is one you sent; only its recipients ack it"
            )));
        }
        receipt(&tx, now, id, agent, true, true)?;
        event(&tx, now, agent, "message.acked", json!({ "id": id }))?;
        tx.commit()?;
        Ok(json!({ "id": id, "acked_at": now }))
    }

    /// Whether mail arrived that `agent` has not been told about yet.
    pub fn has_new_mail(&self, agent: &str) -> Result<bool> {
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM messages m WHERE {VISIBLE} AND NOT EXISTS \
             (SELECT 1 FROM receipts r WHERE r.message_id = m.id AND r.agent = ?1))"
        );
        Ok(self.conn.query_row(&sql, [agent], |r| r.get(0))?)
    }

    /// Mail `agent` has not been told about; marks it delivered (and read).
    pub fn new_mail(&mut self, agent: &str, mark_read: bool) -> Result<Vec<Message>> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let sql = format!(
            "SELECT {MSG_COLS} FROM messages m WHERE {VISIBLE} AND NOT EXISTS \
             (SELECT 1 FROM receipts r WHERE r.message_id = m.id AND r.agent = ?1) ORDER BY m.id"
        );
        let msgs = {
            let mut stmt = tx.prepare(&sql)?;
            let rows = stmt.query_map([agent], message_row)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for m in &msgs {
            receipt(&tx, now, m.id, agent, mark_read, false)?;
        }
        tx.commit()?;
        Ok(msgs)
    }

    // ---- tasks -------------------------------------------------------------

    pub fn file_task(&mut self, filer: &str, a: FileTaskArgs) -> Result<Task> {
        let title = a.title.trim();
        if title.is_empty() {
            return Err(Error::Invalid("a task needs a title".into()));
        }
        check_len("task body", &a.body)?;
        let now = self.now();
        let tx = self.conn.transaction()?;
        for id in a
            .parent_id
            .iter()
            .chain(&a.discovered_from)
            .chain(&a.depends_on)
        {
            get_task(&tx, *id)?;
        }
        let discovered_from = match a.discovered_from {
            Some(id) => Some(id),
            None => match claimed_by(&tx, filer)?.as_slice() {
                [only] => Some(only.id),
                _ => None,
            },
        };
        tx.execute(
            "INSERT INTO tasks (created_at, updated_at, title, body, parent_id, \
             discovered_from, filed_by) VALUES (?1, ?1, ?2, ?3, ?4, ?5, ?6)",
            params![now, title, a.body, a.parent_id, discovered_from, filer],
        )?;
        let id = tx.last_insert_rowid();
        for dep in &a.depends_on {
            tx.execute(
                "INSERT OR IGNORE INTO task_deps (created_at, task_id, depends_on) \
                 VALUES (?1, ?2, ?3)",
                params![now, id, dep],
            )?;
        }
        event(
            &tx,
            now,
            filer,
            "task.filed",
            json!({ "id": id, "title": title }),
        )?;
        let task = get_task(&tx, id)?;
        tx.commit()?;
        Ok(task)
    }

    pub fn task(&self, id: i64) -> Result<Task> {
        get_task(&self.conn, id)
    }

    /// Queue open tasks for the scheduler, which starts an agent on each as
    /// it becomes ready and a slot frees up. Returns how many were queued.
    pub fn queue(&mut self, ids: &[i64]) -> Result<usize> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let mut n = 0;
        for &id in ids {
            let task = get_task(&tx, id)?;
            if task.status != TaskStatus::Open {
                return Err(Error::Invalid(format!(
                    "task #{id} is {}; only open tasks can be queued",
                    task.status
                )));
            }
            n += tx.execute(
                "INSERT OR IGNORE INTO queue (task_id, queued_at) VALUES (?1, ?2)",
                params![id, now],
            )?;
        }
        event(&tx, now, HUMAN, "task.queued", json!({ "ids": ids }))?;
        tx.commit()?;
        Ok(n)
    }

    /// Take `id` off the queue, e.g. because an agent could not be started.
    pub fn unqueue(&mut self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM queue WHERE task_id = ?1", [id])?;
        Ok(())
    }

    /// Queued tasks that are ready to start, oldest first.
    pub fn queued_ready(&self) -> Result<Vec<Task>> {
        query_tasks(
            &self.conn,
            &format!(
                "{TASK_SELECT} WHERE t.id IN (SELECT task_id FROM queue) AND {READY} ORDER BY t.id"
            ),
            [],
        )
    }

    pub fn tasks(&self, a: &TaskListArgs) -> Result<Vec<Task>> {
        let filter = if a.ready {
            READY.to_owned()
        } else if let Some(s) = a.status {
            format!("t.status = '{s}'")
        } else if a.all {
            "1".to_owned()
        } else {
            "t.status <> 'done'".to_owned()
        };
        query_tasks(
            &self.conn,
            &format!("{TASK_SELECT} WHERE {filter} ORDER BY t.id"),
            [],
        )
    }

    pub fn claim(&mut self, agent: &str, id: i64) -> Result<Task> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let task = claim_tx(&tx, now, agent, id)?;
        tx.commit()?;
        Ok(task)
    }

    pub fn update_task(&mut self, agent: &str, a: UpdateTaskArgs) -> Result<Task> {
        if a.status == Some(TaskStatus::Claimed) {
            return Err(Error::Invalid("use `claim` to take a task".into()));
        }
        if a.status.is_none() && a.title.is_none() && a.body.is_none() && a.branch.is_none() {
            return Err(Error::Invalid(
                "nothing to update; pass status, title, body or branch".into(),
            ));
        }
        if let Some(body) = &a.body {
            check_len("task body", body)?;
        }
        let now = self.now();
        let tx = self.conn.transaction()?;
        let task = get_task(&tx, a.id)?;
        if let Some(owner) = foreign_assignee(&task, agent) {
            return Err(Error::Conflict(format!(
                "task #{} is claimed by `{owner}`; message them or the human instead",
                a.id
            )));
        }
        tx.execute(
            "UPDATE tasks SET title = COALESCE(?2, title), body = COALESCE(?3, body), \
             branch = COALESCE(?4, branch), status = COALESCE(?5, status), \
             assignee = CASE WHEN ?5 = 'open' THEN NULL ELSE assignee END, updated_at = ?6 \
             WHERE id = ?1",
            params![a.id, a.title, a.body, a.branch, a.status, now],
        )?;
        event(
            &tx,
            now,
            agent,
            "task.updated",
            json!({ "id": a.id, "status": a.status, "title": a.title, "branch": a.branch }),
        )?;
        let task = get_task(&tx, a.id)?;
        tx.commit()?;
        Ok(task)
    }

    /// Finish a task: mark it done, release the agent's leases and tell
    /// whoever filed it.
    pub fn done(&mut self, agent: &str, a: DoneArgs) -> Result<DoneResult> {
        let summary = a.summary.unwrap_or_default();
        check_len("summary", &summary)?;
        let now = self.now();
        let tx = self.conn.transaction()?;
        let task = match a.task_id {
            Some(id) => {
                let t = get_task(&tx, id)?;
                if let Some(owner) = foreign_assignee(&t, agent) {
                    return Err(Error::Conflict(format!(
                        "task #{id} is assigned to `{owner}`, not you"
                    )));
                }
                t
            }
            None => match claimed_by(&tx, agent)?.as_slice() {
                [only] => only.clone(),
                [] => {
                    return Err(Error::Invalid(
                        "you have no claimed task; pass task_id".into(),
                    ));
                }
                many => {
                    return Err(Error::Invalid(format!(
                        "you hold several tasks ({}); pass task_id",
                        id_list(many.iter().map(|t| t.id))
                    )));
                }
            },
        };
        tx.execute(
            "UPDATE tasks SET status = 'done', updated_at = ?2 WHERE id = ?1",
            params![task.id, now],
        )?;
        let released = tx.execute("DELETE FROM leases WHERE holder = ?1", [agent])?;
        let mut sent = None;
        let notified = (task.filed_by != agent).then(|| task.filed_by.clone());
        if let Some(filer) = &notified {
            let args = SendArgs {
                to: filer.clone(),
                subject: format!("Done: #{} {}", task.id, task.title),
                body: summary,
                kind: Kind::Done,
                refs: a.refs,
                ack_required: false,
                idempotency_key: Some(format!("done:{}:{agent}", task.id)),
            };
            let (msg, fresh) = send_tx(&tx, now, agent, &args, None)?;
            sent = fresh.then_some(msg);
        }
        if agent != HUMAN && claimed_by(&tx, agent)?.is_empty() {
            tx.execute("UPDATE agents SET status = 'done' WHERE name = ?1", [agent])?;
        }
        event(
            &tx,
            now,
            agent,
            "task.done",
            json!({ "id": task.id, "released": released }),
        )?;
        let task = get_task(&tx, task.id)?;
        tx.commit()?;
        self.new_messages.extend(sent);
        Ok(DoneResult {
            task,
            released,
            notified,
        })
    }

    // ---- leases ------------------------------------------------------------

    /// Take or renew a lease. Fails if another holder's lease overlaps and
    /// either side wants exclusivity.
    pub fn lease(&mut self, holder: &str, a: LeaseArgs) -> Result<Lease> {
        let resource = Resource::parse(&a.resource)?;
        let ttl = a.ttl_secs.unwrap_or(DEFAULT_LEASE_SECS);
        if !(1..=MAX_LEASE_SECS).contains(&ttl) {
            return Err(Error::Invalid(format!(
                "ttl_secs must be between 1 and {MAX_LEASE_SECS}; renew long leases instead"
            )));
        }
        let key = resource.to_string();
        let now = self.now();
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM leases WHERE expires_at <= ?1", [now])?;
        for l in query_leases(&tx, "holder <> ?1", [holder])? {
            let theirs = Resource::parse(&l.resource)?;
            if (a.exclusive || l.exclusive) && theirs.overlaps(&resource) {
                return Err(Error::Conflict(format!(
                    "lease on `{}` held by `{}` until {}; message them or wait",
                    l.resource,
                    l.holder,
                    utc_hhmm(l.expires_at)
                )));
            }
        }
        tx.execute(
            "INSERT INTO leases (created_at, resource, holder, exclusive, expires_at, ttl_secs) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(resource, holder) DO UPDATE SET \
             exclusive = excluded.exclusive, expires_at = excluded.expires_at, \
             ttl_secs = excluded.ttl_secs",
            params![now, key, holder, a.exclusive, now + ttl, ttl],
        )?;
        event(
            &tx,
            now,
            holder,
            "lease.taken",
            json!({ "resource": key, "exclusive": a.exclusive, "expires_at": now + ttl }),
        )?;
        let lease = query_leases(&tx, "holder = ?1 AND resource = ?2", params![holder, key])?
            .pop()
            .ok_or_else(|| Error::NotFound("lease vanished".into()))?;
        tx.commit()?;
        Ok(lease)
    }

    /// Extend `holder`'s live leases by their own length once less than half
    /// of it remains, while the holder is active. Activity implies intent;
    /// idle, done and failed agents stop renewing and their leases lapse.
    /// Returns how many were renewed.
    pub fn renew_leases(&mut self, holder: &str) -> Result<usize> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "UPDATE leases SET expires_at = ?2 + ttl_secs \
             WHERE holder = ?1 AND expires_at > ?2 AND (expires_at - ?2) * 2 < ttl_secs \
             AND EXISTS (SELECT 1 FROM agents WHERE name = ?1 AND status = 'active')",
            params![holder, now],
        )?;
        if n > 0 {
            event(&tx, now, holder, "lease.renewed", json!({ "count": n }))?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Delete state older than `days`: events, messages nobody still owes an
    /// ack on (with their receipts), expired leases, and receipts of reaped
    /// agents. Tasks are kept whatever their age.
    pub fn prune(&mut self, days: i64) -> Result<Pruned> {
        let now = self.now();
        let cutoff = now - days * 86_400;
        let tx = self.conn.transaction()?;
        let events = tx.execute("DELETE FROM events WHERE created_at < ?1", [cutoff])?;
        // Mail still waiting for its recipient's ack stays however old it is.
        // Fix the doomed set first: receipts reference messages, and whether
        // a message is owed an ack depends on the receipts being deleted.
        tx.execute(
            "CREATE TEMP TABLE doomed AS SELECT id FROM messages WHERE created_at < ?1 \
             AND NOT (ack_required AND to_agent NOT LIKE 'topic:%' AND NOT EXISTS \
             (SELECT 1 FROM receipts r WHERE r.message_id = messages.id \
             AND r.agent = messages.to_agent AND r.acked_at IS NOT NULL))",
            [cutoff],
        )?;
        let receipts = tx.execute(
            "DELETE FROM receipts WHERE message_id IN (SELECT id FROM doomed) \
             OR agent IN (SELECT name FROM agents WHERE reaped_at IS NOT NULL)",
            [],
        )?;
        let messages = tx.execute(
            "DELETE FROM messages WHERE id IN (SELECT id FROM doomed)",
            [],
        )?;
        tx.execute("DROP TABLE temp.doomed", [])?;
        let leases = tx.execute("DELETE FROM leases WHERE expires_at <= ?1", [now])?;
        tx.commit()?;
        self.conn.execute_batch("PRAGMA optimize;")?;
        Ok(Pruned {
            events,
            messages,
            receipts,
            leases,
        })
    }

    /// Release one lease, or every lease `holder` has.
    pub fn release(&mut self, holder: &str, a: ReleaseArgs) -> Result<Value> {
        let now = self.now();
        let tx = self.conn.transaction()?;
        let released = match &a.resource {
            Some(r) => {
                let key = Resource::parse(r)?.to_string();
                let n = tx.execute(
                    "DELETE FROM leases WHERE holder = ?1 AND resource = ?2",
                    params![holder, key],
                )?;
                if n == 0 {
                    let held: Vec<String> =
                        query_leases(&tx, "holder = ?1 AND expires_at > ?2", params![holder, now])?
                            .into_iter()
                            .map(|l| l.resource)
                            .collect();
                    return Err(Error::NotFound(format!(
                        "you hold no lease on `{key}`; your leases: {}",
                        if held.is_empty() {
                            "none".into()
                        } else {
                            held.join(", ")
                        }
                    )));
                }
                n
            }
            None => tx.execute("DELETE FROM leases WHERE holder = ?1", [holder])?,
        };
        event(
            &tx,
            now,
            holder,
            "lease.released",
            json!({ "resource": a.resource, "count": released }),
        )?;
        tx.commit()?;
        Ok(json!({ "released": released }))
    }

    /// Active leases, optionally only those of `holder`.
    pub fn leases(&self, holder: Option<&str>) -> Result<Vec<Lease>> {
        let now = self.now();
        match holder {
            Some(h) => query_leases(
                &self.conn,
                "expires_at > ?1 AND holder = ?2",
                params![now, h],
            ),
            None => query_leases(&self.conn, "expires_at > ?1", [now]),
        }
    }

    /// The exclusive lease, held by someone else, that forbids `agent`
    /// editing `path` (relative to the repository root).
    pub fn check_edit(&self, agent: &str, path: &str) -> Result<Option<Lease>> {
        if agent == HUMAN {
            return Ok(None);
        }
        let path = glob::normalize(path);
        let held = query_leases(
            &self.conn,
            "exclusive = 1 AND holder <> ?1 AND expires_at > ?2 AND resource LIKE 'path:%'",
            params![agent, self.now()],
        )?;
        Ok(held
            .into_iter()
            .find(|l| glob::matches(&l.resource["path:".len()..], &path)))
    }

    /// `agent` is about to edit `path`. Blocked if another agent holds it
    /// exclusively; otherwise, with `lock`, take an exclusive lease on the
    /// file unless one of the agent's own leases already covers it. A lock
    /// that would overlap someone's shared lease is skipped, not an error:
    /// shared leases admit edits.
    pub fn edit(&mut self, agent: &str, path: &str, lock: bool) -> Result<EditCheck> {
        if let Some(l) = self.check_edit(agent, path)? {
            return Ok(EditCheck {
                blocked: Some(l),
                locked: None,
            });
        }
        let path = glob::normalize(path);
        if !lock || agent == HUMAN {
            return Ok(EditCheck::default());
        }
        let covered = query_leases(
            &self.conn,
            "holder = ?1 AND expires_at > ?2 AND resource LIKE 'path:%'",
            params![agent, self.now()],
        )?
        .iter()
        .any(|l| glob::matches(&l.resource["path:".len()..], &path));
        if covered {
            return Ok(EditCheck::default());
        }
        let resource = format!("path:{path}");
        let args = LeaseArgs {
            resource: resource.clone(),
            exclusive: true,
            ttl_secs: None,
        };
        match self.lease(agent, args) {
            Ok(_) => Ok(EditCheck {
                blocked: None,
                locked: Some(resource),
            }),
            Err(Error::Conflict(_)) => Ok(EditCheck::default()),
            Err(e) => Err(e),
        }
    }

    // ---- views -------------------------------------------------------------

    /// What a starting session needs to know. Records its session id.
    pub fn session_context(&mut self, agent: &str, a: SessionArgs) -> Result<SessionContext> {
        if let Some(sid) = &a.session_id {
            self.conn.execute(
                "UPDATE agents SET session_id = ?2, status = 'active' WHERE name = ?1",
                params![agent, sid],
            )?;
        }
        Ok(SessionContext {
            agent: find_agent(&self.conn, agent)?,
            tasks: claimed_by(&self.conn, agent)?,
            leases: self.leases(Some(agent))?,
            unread: self.inbox(agent, false)?,
        })
    }

    pub fn status(&self) -> Result<Status> {
        let mut stmt = self.conn.prepare(
            "SELECT id, created_at, actor, kind, data FROM events ORDER BY id DESC LIMIT 15",
        )?;
        let events = stmt
            .query_map([], |r| {
                Ok(Event {
                    id: r.get(0)?,
                    created_at: r.get(1)?,
                    actor: r.get(2)?,
                    kind: r.get(3)?,
                    data: parse_json(r.get::<_, String>(4)?),
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Status {
            now: self.now(),
            agents: self.agents()?,
            tasks: self.tasks(&TaskListArgs::default())?,
            leases: self.leases(None)?,
            human_unread: inbox_query(&self.conn, HUMAN)?.len(),
            events,
        })
    }
}

// ---- helpers shared by operations --------------------------------------------

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// `15:40 UTC`, for messages that say how long something lasts.
pub fn utc_hhmm(ts: i64) -> String {
    let s = ts.rem_euclid(86_400);
    format!("{:02}:{:02} UTC", s / 3600, (s % 3600) / 60)
}

fn validate_agent_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "invalid agent name `{name}`; use 1-64 letters, digits, `-`, `_` or `.`"
        )))
    }
}

fn check_len(what: &str, s: &str) -> Result<()> {
    let n = s.chars().count();
    if n > MAX_BODY_CHARS {
        return Err(Error::Invalid(format!(
            "{what} is {n} characters; the limit is {MAX_BODY_CHARS}. \
             Put large content in a file or commit and pass it in refs"
        )));
    }
    Ok(())
}

fn id_list(ids: impl Iterator<Item = i64>) -> String {
    ids.map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn parse_json(s: String) -> Value {
    serde_json::from_str(&s).unwrap_or(Value::Null)
}

/// The assignee of a claimed task, if it is someone other than `agent`
/// (and `agent` is not the human, who may change anything).
fn foreign_assignee(task: &Task, agent: &str) -> Option<String> {
    match &task.assignee {
        Some(a) if a != agent && agent != HUMAN && task.status == TaskStatus::Claimed => {
            Some(a.clone())
        }
        _ => None,
    }
}

fn event(c: &Connection, now: i64, actor: &str, kind: &str, data: Value) -> Result<()> {
    c.execute(
        "INSERT INTO events (created_at, actor, kind, data) VALUES (?1, ?2, ?3, ?4)",
        params![now, actor, kind, data.to_string()],
    )?;
    Ok(())
}

fn agent_row(r: &Row) -> rusqlite::Result<Agent> {
    Ok(Agent {
        id: r.get(0)?,
        created_at: r.get(1)?,
        name: r.get(2)?,
        harness: r.get(3)?,
        worktree_path: r.get(4)?,
        branch: r.get(5)?,
        session_id: r.get(6)?,
        status: r.get(7)?,
        last_seen_at: r.get(8)?,
        pid: r.get(9)?,
        paused_until: r.get(10)?,
    })
}

fn find_agent(c: &Connection, name: &str) -> Result<Option<Agent>> {
    Ok(c.query_row(
        &format!("{AGENT_SELECT} WHERE name = ?1"),
        [name],
        agent_row,
    )
    .optional()?)
}

fn next_agent_name(c: &Connection) -> Result<String> {
    let mut stmt = c.prepare("SELECT name FROM agents WHERE name LIKE 'agent-%'")?;
    let max = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .filter_map(|n| n.ok()?["agent-".len()..].parse::<u32>().ok())
        .max()
        .unwrap_or(0);
    Ok(format!("agent-{}", max + 1))
}

fn validate_mail(c: &Connection, from: &str, a: &SendArgs) -> Result<()> {
    if a.subject.trim().is_empty() {
        return Err(Error::Invalid("mail needs a subject".into()));
    }
    check_len("body", &a.body)?;
    if a.to == from {
        return Err(Error::Invalid("you cannot send mail to yourself".into()));
    }
    if a.to == HUMAN || find_agent(c, &a.to)?.is_some() {
        return Ok(());
    }
    if let Some(topic) = a.to.strip_prefix("topic:") {
        return validate_agent_name(topic)
            .map_err(|_| Error::Invalid(format!("invalid topic `{}`; use topic:<name>", a.to)));
    }
    let mut stmt = c.prepare("SELECT name FROM agents ORDER BY name")?;
    let known: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Err(Error::NotFound(format!(
        "no agent named `{}`; send to `human`, `topic:<name>` or one of: {}",
        a.to,
        if known.is_empty() {
            "(no agents yet)".into()
        } else {
            known.join(", ")
        }
    )))
}

/// Insert a message. Returns the message and whether it is new (an existing
/// one is returned when the idempotency key was seen before).
fn send_tx(
    c: &Connection,
    now: i64,
    from: &str,
    a: &SendArgs,
    thread: Option<i64>,
) -> Result<(Message, bool)> {
    if let Some(key) = &a.idempotency_key {
        let seen: Option<(i64, String)> = c
            .query_row(
                "SELECT id, from_agent FROM messages WHERE idempotency_key = ?1",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, sender)) = seen {
            if sender != from {
                return Err(Error::Conflict(format!(
                    "idempotency_key `{key}` was already used by `{sender}`; pick a unique key"
                )));
            }
            return Ok((get_message(c, id)?, false));
        }
    }
    let refs = a.refs.as_ref().unwrap_or(&Value::Null).to_string();
    c.execute(
        "INSERT INTO messages (created_at, thread_id, from_agent, to_agent, kind, subject, \
         body, refs, ack_required, idempotency_key) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            now,
            thread,
            from,
            a.to,
            a.kind,
            a.subject.trim(),
            a.body,
            refs,
            a.ack_required,
            a.idempotency_key
        ],
    )?;
    let id = c.last_insert_rowid();
    if thread.is_none() {
        c.execute("UPDATE messages SET thread_id = id WHERE id = ?1", [id])?;
    }
    event(
        c,
        now,
        from,
        "message.sent",
        json!({ "id": id, "to": a.to, "kind": a.kind }),
    )?;
    Ok((get_message(c, id)?, true))
}

fn message_row(r: &Row) -> rusqlite::Result<Message> {
    Ok(Message {
        id: r.get(0)?,
        created_at: r.get(1)?,
        thread_id: r.get(2)?,
        from_agent: r.get(3)?,
        to_agent: r.get(4)?,
        kind: r.get(5)?,
        subject: r.get(6)?,
        body: r.get(7)?,
        refs: parse_json(r.get(8)?),
        ack_required: r.get(9)?,
    })
}

fn get_message(c: &Connection, id: i64) -> Result<Message> {
    c.query_row(
        &format!("SELECT {MSG_COLS} FROM messages m WHERE m.id = ?1"),
        [id],
        message_row,
    )
    .optional()?
    .ok_or_else(|| Error::NotFound(format!("no message #{id}")))
}

/// A message `agent` may see: addressed to them, or sent by them.
fn visible_message(c: &Connection, agent: &str, id: i64) -> Result<Message> {
    c.query_row(
        &format!(
            "SELECT {MSG_COLS} FROM messages m WHERE m.id = ?2 AND ({VISIBLE} OR m.from_agent = ?1)"
        ),
        params![agent, id],
        message_row,
    )
    .optional()?
    .ok_or_else(|| Error::NotFound(format!("no message #{id} in your mailbox")))
}

fn inbox_query(c: &Connection, agent: &str) -> Result<Vec<InboxEntry>> {
    let sql = format!(
        "SELECT {MSG_COLS}, r.read_at FROM messages m \
         LEFT JOIN receipts r ON r.message_id = m.id AND r.agent = ?1 \
         WHERE {VISIBLE} AND (r.read_at IS NULL OR (m.ack_required = 1 AND r.acked_at IS NULL)) \
         ORDER BY m.id"
    );
    let mut stmt = c.prepare(&sql)?;
    let rows = stmt.query_map([agent], |r| {
        let m = message_row(r)?;
        let read_at: Option<i64> = r.get(10)?;
        Ok(InboxEntry {
            id: m.id,
            created_at: m.created_at,
            thread_id: m.thread_id,
            preview: preview(&m.body),
            from: m.from_agent,
            to: m.to_agent,
            kind: m.kind,
            subject: m.subject,
            ack_required: m.ack_required,
            read: read_at.is_some(),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn preview(body: &str) -> String {
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(PREVIEW_CHARS) {
        Some((i, _)) => format!("{}…", &flat[..i]),
        None => flat,
    }
}

fn receipt(c: &Connection, now: i64, msg: i64, agent: &str, read: bool, acked: bool) -> Result<()> {
    c.execute(
        "INSERT INTO receipts (created_at, message_id, agent, delivered_at, read_at, acked_at) \
         VALUES (?1, ?2, ?3, ?1, CASE WHEN ?4 THEN ?1 END, CASE WHEN ?5 THEN ?1 END) \
         ON CONFLICT(message_id, agent) DO UPDATE SET \
         delivered_at = COALESCE(delivered_at, excluded.delivered_at), \
         read_at = COALESCE(read_at, excluded.read_at), \
         acked_at = COALESCE(acked_at, excluded.acked_at)",
        params![now, msg, agent, read, acked],
    )?;
    Ok(())
}

fn task_row(r: &Row) -> rusqlite::Result<Task> {
    let deps: Option<String> = r.get(11)?;
    let mut depends_on: Vec<i64> = deps
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter_map(|s| s.parse().ok())
        .collect();
    depends_on.sort_unstable();
    Ok(Task {
        id: r.get(0)?,
        created_at: r.get(1)?,
        updated_at: r.get(2)?,
        title: r.get(3)?,
        body: r.get(4)?,
        status: r.get(5)?,
        assignee: r.get(6)?,
        parent_id: r.get(7)?,
        discovered_from: r.get(8)?,
        branch: r.get(9)?,
        filed_by: r.get(10)?,
        depends_on,
    })
}

fn query_tasks(c: &Connection, sql: &str, p: impl rusqlite::Params) -> Result<Vec<Task>> {
    let mut stmt = c.prepare(sql)?;
    let rows = stmt.query_map(p, task_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn get_task(c: &Connection, id: i64) -> Result<Task> {
    query_tasks(c, &format!("{TASK_SELECT} WHERE t.id = ?1"), [id])?
        .pop()
        .ok_or_else(|| Error::NotFound(format!("no task #{id}")))
}

fn claimed_by(c: &Connection, agent: &str) -> Result<Vec<Task>> {
    query_tasks(
        c,
        &format!("{TASK_SELECT} WHERE t.assignee = ?1 AND t.status = 'claimed' ORDER BY t.id"),
        [agent],
    )
}

/// Claim `id` for `agent` if it is still open and ready; otherwise explain why not.
fn claim_tx(c: &Connection, now: i64, agent: &str, id: i64) -> Result<Task> {
    let n = c.execute(
        &format!(
            "UPDATE tasks AS t SET status = 'claimed', assignee = ?2, updated_at = ?3, \
             branch = COALESCE(t.branch, (SELECT branch FROM agents WHERE name = ?2)) \
             WHERE t.id = ?1 AND {READY}"
        ),
        params![id, agent, now],
    )?;
    let task = get_task(c, id)?;
    if n == 0 {
        if task.status == TaskStatus::Claimed && task.assignee.as_deref() == Some(agent) {
            return Ok(task);
        }
        let reason = match task.status {
            TaskStatus::Claimed => format!(
                "task #{id} is already claimed by `{}`",
                task.assignee.as_deref().unwrap_or("?")
            ),
            TaskStatus::Open => {
                let mut stmt = c.prepare(
                    "SELECT d.depends_on FROM task_deps d JOIN tasks dt ON dt.id = d.depends_on \
                     WHERE d.task_id = ?1 AND dt.status <> 'done' ORDER BY d.depends_on",
                )?;
                let waiting = stmt
                    .query_map([id], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                format!("task #{id} is waiting on {}", id_list(waiting.into_iter()))
            }
            s => format!("task #{id} is {s}"),
        };
        return Err(Error::Conflict(format!(
            "{reason}; call `tasks_ready` for claimable work"
        )));
    }
    c.execute(
        "UPDATE agents SET status = 'active' WHERE name = ?1",
        [agent],
    )?;
    event(c, now, agent, "task.claimed", json!({ "id": id }))?;
    Ok(task)
}

fn query_leases(c: &Connection, filter: &str, p: impl rusqlite::Params) -> Result<Vec<Lease>> {
    let mut stmt = c.prepare(&format!("{LEASE_SELECT} WHERE {filter} ORDER BY id"))?;
    let rows = stmt.query_map(p, |r| {
        Ok(Lease {
            id: r.get(0)?,
            created_at: r.get(1)?,
            resource: r.get(2)?,
            holder: r.get(3)?,
            exclusive: r.get(4)?,
            expires_at: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
