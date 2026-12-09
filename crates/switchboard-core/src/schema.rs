use rusqlite::Connection;

/// Each entry upgrades the schema by one `user_version`. Append only.
const MIGRATIONS: &[&str] = &[
    r#"
CREATE TABLE tasks (
    id              INTEGER PRIMARY KEY,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    title           TEXT NOT NULL,
    body            TEXT NOT NULL DEFAULT '',
    status          TEXT NOT NULL DEFAULT 'open'
                    CHECK (status IN ('open', 'claimed', 'blocked', 'done')),
    assignee        TEXT,
    parent_id       INTEGER REFERENCES tasks(id),
    discovered_from INTEGER REFERENCES tasks(id),
    branch          TEXT,
    filed_by        TEXT NOT NULL
);
CREATE INDEX tasks_status ON tasks(status);
CREATE INDEX tasks_assignee ON tasks(assignee) WHERE assignee IS NOT NULL;

CREATE TABLE task_deps (
    id         INTEGER PRIMARY KEY,
    created_at INTEGER NOT NULL,
    task_id    INTEGER NOT NULL REFERENCES tasks(id),
    depends_on INTEGER NOT NULL REFERENCES tasks(id),
    UNIQUE (task_id, depends_on),
    CHECK (task_id <> depends_on)
);

CREATE TABLE agents (
    id            INTEGER PRIMARY KEY,
    created_at    INTEGER NOT NULL,
    name          TEXT NOT NULL UNIQUE,
    harness       TEXT NOT NULL,
    worktree_path TEXT,
    branch        TEXT,
    session_id    TEXT,
    status        TEXT NOT NULL DEFAULT 'active'
                  CHECK (status IN ('active', 'idle', 'done', 'failed')),
    last_seen_at  INTEGER NOT NULL
);

CREATE TABLE messages (
    id              INTEGER PRIMARY KEY,
    created_at      INTEGER NOT NULL,
    thread_id       INTEGER,
    from_agent      TEXT NOT NULL,
    to_agent        TEXT NOT NULL,
    kind            TEXT NOT NULL
                    CHECK (kind IN ('info', 'question', 'needs_decision', 'blocked', 'failed', 'done')),
    subject         TEXT NOT NULL,
    body            TEXT NOT NULL,
    refs            TEXT NOT NULL DEFAULT 'null',
    ack_required    INTEGER NOT NULL DEFAULT 0,
    idempotency_key TEXT UNIQUE
);
CREATE INDEX messages_to ON messages(to_agent, id);
CREATE INDEX messages_thread ON messages(thread_id);

CREATE TABLE receipts (
    id           INTEGER PRIMARY KEY,
    created_at   INTEGER NOT NULL,
    message_id   INTEGER NOT NULL REFERENCES messages(id),
    agent        TEXT NOT NULL,
    delivered_at INTEGER,
    read_at      INTEGER,
    acked_at     INTEGER,
    UNIQUE (message_id, agent)
);

CREATE TABLE leases (
    id         INTEGER PRIMARY KEY,
    created_at INTEGER NOT NULL,
    resource   TEXT NOT NULL,
    holder     TEXT NOT NULL,
    exclusive  INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    UNIQUE (resource, holder)
);
CREATE INDEX leases_expires ON leases(expires_at);

CREATE TABLE events (
    id         INTEGER PRIMARY KEY,
    created_at INTEGER NOT NULL,
    actor      TEXT NOT NULL,
    kind       TEXT NOT NULL,
    data       TEXT NOT NULL DEFAULT '{}'
);
"#,
    // 2: the harness process an agent runs in, for the watchdog.
    "ALTER TABLE agents ADD COLUMN pid INTEGER;",
    // 3: reaped agents keep their row (and name) but leave every listing.
    "ALTER TABLE agents ADD COLUMN reaped_at INTEGER;",
    // 4: a lease's own length, so activity can renew it by the same amount.
    "ALTER TABLE leases ADD COLUMN ttl_secs INTEGER NOT NULL DEFAULT 1800;",
    // 5: tasks the daemon starts agents on by itself, as slots free up.
    "CREATE TABLE queue (task_id INTEGER PRIMARY KEY REFERENCES tasks(id), queued_at INTEGER NOT NULL);",
    // 6: agents stopped by the plan's usage limit, resumed when it resets.
    "ALTER TABLE agents ADD COLUMN paused_until INTEGER;",
];

pub fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(version as usize) {
        conn.execute_batch(&format!(
            "BEGIN; {sql}\nPRAGMA user_version = {}; COMMIT;",
            i + 1
        ))?;
    }
    Ok(())
}
