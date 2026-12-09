//! Shape tool results for agents, who pay tokens for every byte on every
//! turn. The daemon's API stays complete for the CLI and dashboard; this
//! only trims what an MCP session sees.
//!
//! - Empty values are dropped: `null`, `false`, `""`, `[]`. Absent means
//!   false or none.
//! - Unix timestamps become relative: a message's `created_at` becomes
//!   `age` and a lease's `expires_at` becomes `expires_in`. Other timestamps
//!   (`*_at`) are dropped.
//! - Redundant fields go: `thread_id` equal to `id`, `to` or `holder` equal
//!   to the caller, and lease ids, which no tool takes.

use serde_json::{Map, Value};

pub fn lean(v: Value, me: &str, now: i64) -> Value {
    match v {
        Value::Array(items) => Value::Array(items.into_iter().map(|i| lean(i, me, now)).collect()),
        Value::Object(m) => Value::Object(lean_object(m, me, now)),
        v => v,
    }
}

fn lean_object(mut m: Map<String, Value>, me: &str, now: i64) -> Map<String, Value> {
    let is_message = m.contains_key("subject");
    let is_lease = m.contains_key("resource") && m.contains_key("holder");
    if m.get("thread_id") == m.get("id") {
        m.remove("thread_id");
    }
    for key in ["to", "holder"] {
        if m.get(key).and_then(Value::as_str) == Some(me) {
            m.remove(key);
        }
    }
    if is_lease {
        m.remove("id");
    }
    let created = m.remove("created_at").and_then(|v| v.as_i64());
    if is_message && let Some(t) = created {
        m.insert("age".into(), span(now - t).into());
    }
    if let Some(t) = m.remove("expires_at").and_then(|v| v.as_i64()) {
        m.insert("expires_in".into(), span(t - now).into());
    }
    m.retain(|k, _| !k.ends_with("_at"));

    m.into_iter()
        .filter(|(_, v)| !is_empty(v))
        .map(|(k, v)| (k, lean(v, me, now)))
        .collect()
}

fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}

/// `45s`, `12m`, `3h`, `2d`.
fn span(secs: i64) -> String {
    let s = secs.max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trims_messages_tasks_and_leases() {
        let now = 10_000;
        let inbox = json!([{
            "ack_required": false, "created_at": now - 300, "from": "a2", "id": 4,
            "kind": "question", "preview": "WAL?", "read": false, "subject": "cache",
            "thread_id": 4, "to": "a1", "refs": null
        }]);
        assert_eq!(
            lean(inbox, "a1", now),
            json!([{ "age": "5m", "from": "a2", "id": 4, "kind": "question",
                     "preview": "WAL?", "subject": "cache" }])
        );

        let reply =
            json!({ "id": 5, "thread_id": 4, "to": "a2", "subject": "re", "ack_required": true });
        assert_eq!(
            lean(reply.clone(), "a1", now)["thread_id"],
            4,
            "a real thread is kept"
        );
        assert_eq!(lean(reply.clone(), "a1", now)["to"], "a2");
        assert_eq!(lean(reply, "a1", now)["ack_required"], true);

        let task = json!({ "id": 1, "title": "t", "status": "open", "body": "", "filed_by": "human",
                           "created_at": 1, "updated_at": 2, "depends_on": [] });
        assert_eq!(
            lean(task, "a1", now),
            json!({ "id": 1, "title": "t", "status": "open", "filed_by": "human" })
        );

        let lease = json!({ "id": 9, "created_at": now, "resource": "path:src/**", "holder": "a1",
                            "exclusive": true, "expires_at": now + 1800 });
        assert_eq!(
            lean(lease, "a1", now),
            json!({ "resource": "path:src/**", "exclusive": true, "expires_in": "30m" })
        );
    }

    #[test]
    fn nested_results_are_trimmed_too() {
        let done = json!({ "task": { "id": 1, "updated_at": 5, "branch": null }, "released": 0 });
        assert_eq!(
            lean(done, "a1", 10),
            json!({ "task": { "id": 1 }, "released": 0 })
        );
    }
}
