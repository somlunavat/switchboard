//! One integration test per MCP tool, each against a fresh SQLite file,
//! driven through `dispatch` exactly as the daemon does.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use serde_json::{Value, json};
use switchboard_core::{Store, api::dispatch};

struct Db {
    store: Store,
    path: PathBuf,
    clock: Arc<AtomicI64>,
}

impl Db {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("switchboard-core-{}-{name}.db", std::process::id()));
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
        let mut store = Store::open(&path).unwrap();
        let clock = Arc::new(AtomicI64::new(1_700_000_000));
        let c = clock.clone();
        store.set_clock(move || c.load(Ordering::SeqCst));
        Self { store, path, clock }
    }

    fn ok(&mut self, agent: &str, op: &str, args: Value) -> Value {
        dispatch(&mut self.store, agent, op, args)
            .unwrap_or_else(|e| panic!("{agent} {op} failed: {e}"))
    }

    fn err(&mut self, agent: &str, op: &str, args: Value) -> String {
        match dispatch(&mut self.store, agent, op, args) {
            Ok(v) => panic!("{agent} {op} should fail, got {v}"),
            Err(e) => e.to_string(),
        }
    }

    fn advance(&self, secs: i64) {
        self.clock.fetch_add(secs, Ordering::SeqCst);
    }

    /// Register agents by having them make a call.
    fn with_agents(mut self, names: &[&str]) -> Self {
        for n in names {
            self.ok(n, "inbox", Value::Null);
        }
        self
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", self.path.display()));
        }
    }
}

fn ids(v: &Value) -> Vec<i64> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect()
}

#[test]
fn inbox() {
    let mut db = Db::new("inbox").with_agents(&["a1", "a2"]);
    let m = db.ok(
        "human",
        "send",
        json!({"to": "a1", "subject": "hi", "body": "hello there"}),
    );
    db.ok(
        "a2",
        "send",
        json!({"to": "topic:build", "subject": "ci red", "body": "x"}),
    );

    let inbox = db.ok("a1", "inbox", Value::Null);
    assert_eq!(
        inbox.as_array().unwrap().len(),
        2,
        "direct + topic: {inbox}"
    );
    assert_eq!(inbox[0]["preview"], "hello there");
    assert_eq!(inbox[0]["read"], false);

    // Listing delivers but does not read: the mail stays until read.
    assert_eq!(ids(&db.ok("a1", "inbox", Value::Null)).len(), 2);
    db.ok("a1", "read", json!({"id": m["id"]}));
    assert_eq!(
        db.ok("a1", "inbox", Value::Null).as_array().unwrap().len(),
        1
    );

    // Callers that show mail in full (the human CLI) can mark it read on
    // listing; unacked mail still stays.
    let ack = db.ok(
        "a2",
        "send",
        json!({"to": "a1", "subject": "sign off", "ack_required": true}),
    );
    let shown = db.ok("a1", "inbox", json!({"mark_read": true}));
    assert_eq!(shown.as_array().unwrap().len(), 2);
    assert_eq!(
        ids(&db.ok("a1", "inbox", Value::Null)),
        vec![ack["id"].as_i64().unwrap()]
    );

    // Senders don't get their own topic mail.
    assert!(
        db.ok("a2", "inbox", Value::Null)
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn read() {
    let mut db = Db::new("read").with_agents(&["a1", "a2"]);
    let m = db.ok(
        "human",
        "send",
        json!({"to": "a1", "subject": "s", "body": "full body", "refs": {"paths": ["src/x.rs"]}}),
    );
    let got = db.ok("a1", "read", json!({"id": m["id"]}));
    assert_eq!(got["body"], "full body");
    assert_eq!(got["refs"]["paths"][0], "src/x.rs");

    let err = db.err("a2", "read", json!({"id": m["id"]}));
    assert!(err.contains("not") || err.contains("no message"), "{err}");
    assert!(
        db.err("a1", "read", json!({"id": 999}))
            .contains("no message #999")
    );
    assert!(
        db.err("a1", "read", json!({"idd": 1}))
            .contains("unknown field")
    );
}

#[test]
fn send() {
    let mut db = Db::new("send").with_agents(&["a1"]);
    let a = db.ok("a1", "send", json!({"to": "human", "subject": "need call", "kind": "needs_decision", "idempotency_key": "k1"}));
    let b = db.ok("a1", "send", json!({"to": "human", "subject": "need call", "kind": "needs_decision", "idempotency_key": "k1"}));
    assert_eq!(
        a["id"], b["id"],
        "idempotent retry returns the same message"
    );
    assert_eq!(a["thread_id"], a["id"]);
    assert_eq!(db.store.take_new_messages().len(), 1);

    let err = db.err("a1", "send", json!({"to": "ghost", "subject": "x"}));
    assert!(
        err.contains("no agent named `ghost`") && err.contains("a1"),
        "{err}"
    );
    let err = db.err(
        "a1",
        "send",
        json!({"to": "human", "subject": "x", "body": "y".repeat(10_001)}),
    );
    assert!(err.contains("limit is 10000"), "{err}");
    let err = db.err(
        "a1",
        "send",
        json!({"to": "human", "subject": "x", "kind": "urgent"}),
    );
    assert!(err.contains("unknown variant"), "{err}");
    let err = db.err(
        "human",
        "send",
        json!({"to": "a1", "subject": "x", "idempotency_key": "k1"}),
    );
    assert!(err.contains("already used by `a1`"), "{err}");
}

#[test]
fn reply() {
    let mut db = Db::new("reply").with_agents(&["a1"]);
    let q = db.ok(
        "human",
        "send",
        json!({"to": "a1", "subject": "which db?", "kind": "question"}),
    );
    let r = db.ok("a1", "reply", json!({"id": q["id"], "body": "sqlite"}));
    assert_eq!(r["to"], "human");
    assert_eq!(r["thread_id"], q["id"]);
    assert_eq!(r["subject"], "Re: which db?");

    let rr = db.ok("human", "reply", json!({"id": r["id"], "body": "ok"}));
    assert_eq!(rr["to"], "a1");
    assert_eq!(rr["subject"], "Re: which db?");
    assert_eq!(rr["thread_id"], q["id"]);
}

#[test]
fn ack() {
    let mut db = Db::new("ack").with_agents(&["a1"]);
    let m = db.ok(
        "human",
        "send",
        json!({"to": "a1", "subject": "freeze main", "ack_required": true}),
    );
    db.ok("a1", "read", json!({"id": m["id"]}));
    let inbox = db.ok("a1", "inbox", Value::Null);
    assert_eq!(
        ids(&inbox),
        vec![m["id"].as_i64().unwrap()],
        "stays until acked"
    );
    assert_eq!(inbox[0]["read"], true);

    db.ok("a1", "ack", json!({"id": m["id"]}));
    assert!(
        db.ok("a1", "inbox", Value::Null)
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        db.err("human", "ack", json!({"id": m["id"]}))
            .contains("you sent")
    );
}

#[test]
fn tasks_ready() {
    let mut db = Db::new("tasks_ready");
    let a = db.ok("human", "file_task", json!({"title": "schema"}));
    let b = db.ok(
        "human",
        "file_task",
        json!({"title": "api", "depends_on": [a["id"]]}),
    );
    assert_eq!(
        ids(&db.ok("a1", "tasks_ready", Value::Null)),
        vec![a["id"].as_i64().unwrap()]
    );

    db.ok(
        "human",
        "update_task",
        json!({"id": a["id"], "status": "done"}),
    );
    assert_eq!(
        ids(&db.ok("a1", "tasks_ready", Value::Null)),
        vec![b["id"].as_i64().unwrap()]
    );
}

#[test]
fn claim() {
    let mut db = Db::new("claim");
    let t = db.ok("human", "file_task", json!({"title": "fix bug"}));
    let got = db.ok("a1", "claim", json!({"id": t["id"]}));
    assert_eq!(got["status"], "claimed");
    assert_eq!(got["assignee"], "a1");
    db.ok("a1", "claim", json!({"id": t["id"]})); // idempotent for the holder

    let err = db.err("a2", "claim", json!({"id": t["id"]}));
    assert!(err.contains("already claimed by `a1`"), "{err}");

    let blocked = db.ok(
        "human",
        "file_task",
        json!({"title": "later", "depends_on": [t["id"]]}),
    );
    let err = db.err("a2", "claim", json!({"id": blocked["id"]}));
    assert!(err.contains(&format!("waiting on #{}", t["id"])), "{err}");
    assert!(
        db.err("a2", "claim", json!({"id": 404}))
            .contains("no task #404")
    );
}

#[test]
fn update_task() {
    let mut db = Db::new("update_task");
    let t = db.ok("human", "file_task", json!({"title": "t"}));
    db.ok("a1", "claim", json!({"id": t["id"]}));

    let err = db.err(
        "a2",
        "update_task",
        json!({"id": t["id"], "status": "blocked"}),
    );
    assert!(err.contains("claimed by `a1`"), "{err}");
    let err = db.err(
        "a1",
        "update_task",
        json!({"id": t["id"], "status": "claimed"}),
    );
    assert!(err.contains("use `claim`"), "{err}");

    let up = db.ok(
        "a1",
        "update_task",
        json!({"id": t["id"], "status": "blocked", "branch": "fix/t"}),
    );
    assert_eq!(up["status"], "blocked");
    assert_eq!(up["branch"], "fix/t");

    let reopened = db.ok(
        "human",
        "update_task",
        json!({"id": t["id"], "status": "open"}),
    );
    assert!(
        reopened.get("assignee").is_none(),
        "reopening clears assignee"
    );
}

#[test]
fn file_task() {
    let mut db = Db::new("file_task");
    let parent = db.ok(
        "human",
        "file_task",
        json!({"title": "epic", "body": "big"}),
    );
    db.ok("a1", "claim", json!({"id": parent["id"]}));
    let found = db.ok(
        "a1",
        "file_task",
        json!({"title": "flaky test", "parent_id": parent["id"]}),
    );
    assert_eq!(found["filed_by"], "a1");
    assert_eq!(
        found["discovered_from"], parent["id"],
        "defaults to current task"
    );
    assert_eq!(found["status"], "open");

    assert!(
        db.err("a1", "file_task", json!({"title": " "}))
            .contains("needs a title")
    );
    assert!(
        db.err("a1", "file_task", json!({"title": "x", "depends_on": [77]}))
            .contains("no task #77")
    );
}

#[test]
fn lease() {
    let mut db = Db::new("lease");
    let l = db.ok(
        "a1",
        "lease",
        json!({"resource": "path:src/store/**", "ttl_secs": 600}),
    );
    assert_eq!(l["exclusive"], true);

    let err = db.err("a2", "lease", json!({"resource": "path:src/store/db.rs"}));
    assert!(
        err.contains("held by `a1` until") && err.contains("UTC"),
        "{err}"
    );
    db.ok("a2", "lease", json!({"resource": "path:docs/**"}));

    // Shared leases coexist; exclusive ones don't join them.
    db.ok(
        "a1",
        "lease",
        json!({"resource": "port:3000", "exclusive": false}),
    );
    db.ok(
        "a2",
        "lease",
        json!({"resource": "port:3000", "exclusive": false}),
    );
    assert!(
        db.err("a3", "lease", json!({"resource": "port:3000"}))
            .contains("held by")
    );

    // Expiry frees the resource; renewal keeps it.
    db.advance(601);
    db.ok("a2", "lease", json!({"resource": "path:src/store/db.rs"}));
    assert!(
        db.err("a1", "lease", json!({"resource": "path:src/**"}))
            .contains("`a2`")
    );
    assert!(
        db.err("a1", "lease", json!({"resource": "path:/abs"}))
            .contains("relative")
    );
}

#[test]
fn release() {
    let mut db = Db::new("release");
    db.ok("a1", "lease", json!({"resource": "path:a"}));
    db.ok("a1", "lease", json!({"resource": "path:b"}));
    db.ok("a1", "lease", json!({"resource": "port:8080"}));

    assert_eq!(
        db.ok("a1", "release", json!({"resource": "path:a"}))["released"],
        1
    );
    let err = db.err("a1", "release", json!({"resource": "path:zzz"}));
    assert!(err.contains("path:b") && err.contains("port:8080"), "{err}");
    assert_eq!(db.ok("a1", "release", Value::Null)["released"], 2);
    db.ok("a2", "lease", json!({"resource": "path:b"}));
}

#[test]
fn done() {
    let mut db = Db::new("done");
    let t = db.ok("human", "file_task", json!({"title": "ship it"}));
    db.ok("a1", "claim", json!({"id": t["id"]}));
    db.ok("a1", "lease", json!({"resource": "path:src/**"}));
    db.store.take_new_messages();

    let r = db.ok(
        "a1",
        "done",
        json!({"summary": "PR #12 open", "refs": {"pr": 12}}),
    );
    assert_eq!(r["task"]["status"], "done");
    assert_eq!(r["released"], 1);
    assert_eq!(r["notified"], "human");

    let mail = db.ok("human", "inbox", Value::Null);
    assert_eq!(mail[0]["kind"], "done");
    assert_eq!(mail[0]["subject"], format!("Done: #{} ship it", t["id"]));
    assert_eq!(db.store.take_new_messages().len(), 1);
    assert_eq!(db.store.agent("a1").unwrap().status.as_str(), "done");

    // A retry does not notify twice.
    db.ok("a1", "done", json!({"task_id": t["id"]}));
    assert!(db.store.take_new_messages().is_empty());
    assert!(
        db.err("a2", "done", Value::Null)
            .contains("no claimed task")
    );
}

#[test]
fn every_agent_tool_dispatches() {
    let mut db = Db::new("dispatch");
    for tool in switchboard_core::api::AGENT_TOOLS {
        if let Err(e) = dispatch(&mut db.store, "a1", tool, json!({})) {
            assert!(!e.to_string().contains("unknown operation"), "{tool}: {e}");
        }
    }
}

#[test]
fn failed_agent_frees_its_work() {
    let mut db = Db::new("fail");
    let t = db.ok("human", "file_task", json!({"title": "long job"}));
    db.ok("a1", "claim", json!({"id": t["id"]}));
    db.ok("a1", "lease", json!({"resource": "path:src/**"}));
    db.store.set_agent_pid("a1", Some(4242)).unwrap();
    db.store.take_new_messages();

    // A stale pid (the agent was resumed since) is not a failure.
    assert!(!db.store.fail_agent("a1", 1111, "").unwrap());
    assert!(db.store.fail_agent("a1", 4242, "Log: /x.log").unwrap());
    assert!(!db.store.fail_agent("a1", 4242, "").unwrap(), "only once");

    assert_eq!(db.store.agent("a1").unwrap().status.as_str(), "failed");
    assert_eq!(
        db.ok("human", "task_show", json!({"id": t["id"]}))["status"],
        "open"
    );
    db.ok("a2", "lease", json!({"resource": "path:src/lib.rs"}));
    let mail = db.store.take_new_messages();
    assert_eq!(mail.len(), 1);
    assert_eq!(mail[0].kind.as_str(), "failed");
    assert!(mail[0].body.contains("Reopened: #1 long job") && mail[0].body.contains("/x.log"));
}

#[test]
fn usage_limit_pauses_an_agent_until_reset() {
    let mut db = Db::new("pause");
    let t = db.ok("human", "file_task", json!({"title": "long job"}));
    db.ok("a1", "claim", json!({"id": t["id"]}));
    db.ok("a1", "lease", json!({"resource": "path:src/**"}));
    // No session yet: nothing to resume, so it cannot be paused.
    db.store.set_agent_pid("a1", Some(4242)).unwrap();
    assert!(
        !db.store
            .pause_agent("a1", Some(4242), 1_700_009_000)
            .unwrap()
    );
    db.ok(
        "a1",
        "set_status",
        json!({"status": "active", "session_id": "s1"}),
    );

    assert!(
        !db.store
            .pause_agent("a1", Some(1111), 1_700_009_000)
            .unwrap(),
        "stale pid"
    );
    assert!(
        db.store
            .pause_agent("a1", Some(4242), 1_700_009_000)
            .unwrap()
    );
    assert!(
        !db.store.pause_agent("a1", None, 1_700_009_000).unwrap(),
        "only once"
    );
    let a = db.store.agent("a1").unwrap();
    assert_eq!(
        (a.status.as_str(), a.pid, a.paused_until),
        ("idle", None, Some(1_700_009_000))
    );
    // Its task waits for it; its leases do not.
    assert_eq!(
        db.ok("human", "task_show", json!({"id": t["id"]}))["assignee"],
        "a1"
    );
    db.ok("a2", "lease", json!({"resource": "path:src/lib.rs"}));
    assert!(
        db.store.take_new_messages().is_empty(),
        "the daemon reports pauses"
    );

    db.store.wake("a1").unwrap();
    let a = db.store.agent("a1").unwrap();
    assert_eq!((a.status.as_str(), a.paused_until), ("active", None));
    // An idle agent the limit stopped mid-turn pauses too.
    db.ok("a1", "set_status", json!({"status": "idle"}));
    assert!(db.store.pause_agent("a1", None, 1_700_020_000).unwrap());
}

#[test]
fn reaped_agents_leave_status() {
    let mut db = Db::new("reap");
    let t = db.ok("human", "file_task", json!({"title": "small fix"}));
    db.ok("a1", "claim", json!({"id": t["id"]}));
    db.ok("a2", "inbox", json!({}));

    let err = db.err("human", "agent_reap", json!({"name": "a1"}));
    assert!(err.contains("a1 is still active"), "{err}");
    // Idle but holding its task: waiting for an answer, not finished.
    db.ok("a1", "set_status", json!({"status": "idle"}));
    let err = db.err("human", "agent_reap", json!({"name": "a1"}));
    assert!(err.contains("still holds #1"), "{err}");
    assert!(
        db.err("human", "agent_reap", json!({"name": "ghost"}))
            .contains("no agent")
    );

    db.ok(
        "a1",
        "done",
        json!({"task_id": t["id"], "summary": "fixed"}),
    );
    db.ok("human", "agent_reap", json!({"name": "a1"}));
    let names: Vec<_> = db.ok("human", "status", json!({}))["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(names.contains(&"a2".to_owned()) && !names.contains(&"a1".to_owned()));
    // Still resolvable, and only reaped once.
    assert_eq!(
        db.ok("human", "agent_show", json!({"name": "a1"}))["name"],
        "a1"
    );
    assert!(
        db.err("human", "agent_reap", json!({"name": "a1"}))
            .contains("already reaped")
    );
}

#[test]
fn active_agents_keep_their_leases() {
    let mut db = Db::new("renew");
    db.ok(
        "a1",
        "lease",
        json!({"resource": "path:src/**", "ttl_secs": 600}),
    );
    db.ok(
        "a2",
        "lease",
        json!({"resource": "path:docs/**", "ttl_secs": 600}),
    );
    db.ok("a2", "set_status", json!({"status": "idle"}));
    let expiry = |db: &mut Db, who: &str| {
        db.ok("human", "lease_list", json!({}))
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["holder"] == who)
            .map(|l| l["expires_at"].as_i64().unwrap())
    };
    let first = expiry(&mut db, "a1").unwrap();

    // More than half left: nothing to write.
    db.advance(200);
    db.ok("a1", "heartbeat", json!({}));
    assert_eq!(expiry(&mut db, "a1"), Some(first));

    // Under half left: renewed by the lease's own length.
    db.advance(200);
    db.ok("a1", "heartbeat", json!({}));
    db.ok("a2", "heartbeat", json!({}));
    assert_eq!(expiry(&mut db, "a1"), Some(first + 400));

    // Past the original expiry the active agent still holds; the idle one lapsed.
    db.advance(300);
    db.err("a3", "lease", json!({"resource": "path:src/main.rs"}));
    db.ok("a3", "lease", json!({"resource": "path:docs/readme.md"}));
}

#[test]
fn prune_keeps_mail_still_owed_an_ack() {
    let mut db = Db::new("prune");
    db.ok("a1", "inbox", json!({}));
    let read = db.ok("a2", "send", json!({"to": "a1", "subject": "fyi"}));
    let owed = db.ok(
        "a2",
        "send",
        json!({"to": "a1", "subject": "sign off?", "ack_required": true}),
    );
    let acked = db.ok(
        "a2",
        "send",
        json!({"to": "a1", "subject": "ok?", "ack_required": true}),
    );
    db.ok("a1", "read", json!({"id": read["id"]}));
    db.ok("a1", "ack", json!({"id": acked["id"]}));
    db.ok(
        "a1",
        "lease",
        json!({"resource": "port:3000", "ttl_secs": 60}),
    );
    let t = db.ok("human", "file_task", json!({"title": "old task"}));

    db.advance(31 * 86_400);
    let fresh = db.ok("a2", "send", json!({"to": "a1", "subject": "new"}));
    let pruned = db.store.prune(30).unwrap();
    assert_eq!(pruned.messages, 2, "{pruned:?}");
    assert_eq!(pruned.leases, 1);
    assert!(pruned.events >= 5 && pruned.receipts >= 2, "{pruned:?}");

    let inbox: Vec<i64> = db
        .ok("a1", "inbox", json!({}))
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect();
    assert_eq!(
        inbox,
        [owed["id"].as_i64().unwrap(), fresh["id"].as_i64().unwrap()]
    );
    assert!(
        db.err("a1", "read", json!({"id": read["id"]}))
            .contains("no message")
    );
    assert_eq!(
        db.ok("human", "task_show", json!({"id": t["id"]}))["title"],
        "old task"
    );
    // Nothing left to prune.
    assert_eq!(db.store.prune(30).unwrap().messages, 0);
}

#[test]
fn first_edit_locks_the_file() {
    let mut db = Db::new("edit");
    let edit = |db: &mut Db, who: &str, path: &str, lock: bool| {
        db.ok(who, "edit", json!({"path": path, "lock": lock}))
    };
    let held = |db: &mut Db| -> Vec<String> {
        db.ok("human", "lease_list", json!({}))
            .as_array()
            .unwrap()
            .iter()
            .map(|l| {
                format!(
                    "{} {}",
                    l["holder"].as_str().unwrap(),
                    l["resource"].as_str().unwrap()
                )
            })
            .collect()
    };

    // First edit takes the file; a second edit by the same agent adds nothing.
    assert_eq!(
        edit(&mut db, "a1", "./src/parser.rs", true)["locked"],
        "path:src/parser.rs"
    );
    assert_eq!(
        edit(&mut db, "a1", "src/parser.rs", true)["locked"],
        Value::Null
    );
    // Another agent is blocked, and takes nothing.
    let other = edit(&mut db, "a2", "src/parser.rs", true);
    assert_eq!(other["blocked"]["holder"], "a1");
    assert_eq!(held(&mut db), ["a1 path:src/parser.rs"]);

    // Shared files (lock: false) are never locked.
    assert_eq!(
        edit(&mut db, "a2", "Cargo.lock", false),
        json!({"blocked": null, "locked": null})
    );
    // A file under the agent's own directory lease needs no lock of its own.
    db.ok("a2", "lease", json!({"resource": "path:docs/**"}));
    assert_eq!(
        edit(&mut db, "a2", "docs/guide.md", true)["locked"],
        Value::Null
    );
    // Someone's shared lease admits edits, so nothing is locked over it.
    db.ok(
        "a3",
        "lease",
        json!({"resource": "path:web/**", "exclusive": false}),
    );
    assert_eq!(
        edit(&mut db, "a1", "web/app.ts", true),
        json!({"blocked": null, "locked": null})
    );
    // The human is never blocked and never locks.
    assert_eq!(
        edit(&mut db, "human", "src/parser.rs", true),
        json!({"blocked": null, "locked": null})
    );

    // Auto-locks are ordinary leases: `done`-style release frees the file.
    db.ok("a1", "release", json!({}));
    assert_eq!(
        edit(&mut db, "a2", "src/parser.rs", true)["locked"],
        "path:src/parser.rs"
    );
}

#[test]
fn attach_and_detach() {
    let mut db = Db::new("attach");
    // An agent with no session yet cannot be attached to.
    db.ok("a1", "set_status", json!({"status": "active"}));
    assert!(
        db.err("human", "agent_attach", json!({"name": "a1"}))
            .contains("no session")
    );

    let task = db.ok("human", "file_task", json!({"title": "t"}))["id"].clone();
    db.ok(
        "human",
        "spawn_prepare",
        json!({"name": "a2", "harness": "claude-code", "task_id": task, "worktree_root": "/w"}),
    );
    db.ok("human", "agent_pid", json!({"name": "a2", "pid": 4242}));
    db.ok("a2", "session_context", json!({"session_id": "sess-2"}));
    // Attaching hands back the headless process to stop, and leaves the
    // agent active with no process, so the watchdog leaves it alone.
    assert_eq!(
        db.ok("human", "agent_attach", json!({"name": "a2"})),
        json!(4242)
    );
    let a2 = db.ok("human", "agent_show", json!({"name": "a2"}));
    assert_eq!(
        (a2["status"].as_str(), a2["pid"].as_i64()),
        (Some("active"), None)
    );
    // Detaching makes it idle again, so mail resumes it headlessly.
    db.ok("human", "agent_detach", json!({"name": "a2"}));
    assert_eq!(
        db.ok("human", "agent_show", json!({"name": "a2"}))["status"],
        "idle"
    );
    // A detach after mail already resumed it (it has a process) changes nothing.
    db.ok("human", "agent_pid", json!({"name": "a2", "pid": 7}));
    db.ok("a2", "session_context", json!({"session_id": "sess-2"}));
    db.ok("human", "agent_detach", json!({"name": "a2"}));
    assert_eq!(
        db.ok("human", "agent_show", json!({"name": "a2"}))["status"],
        "active"
    );
}
