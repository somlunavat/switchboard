//! Rows as the store returns them, and the arguments operations accept.

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Error;

macro_rules! str_enum {
    ($(#[$outer:meta])* $name:ident { $($(#[$attr:meta])* $var:ident => $s:literal),+ $(,)? }) => {
        $(#[$outer])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($(#[$attr])* $var),+ }

        impl $name {
            pub const ALL: &'static [&'static str] = &[$($s),+];
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$var => $s),+ }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl std::str::FromStr for $name {
            type Err = Error;
            fn from_str(s: &str) -> Result<Self, Error> {
                match s {
                    $($s => Ok(Self::$var),)+
                    _ => Err(Error::Invalid(format!(
                        "unknown {} `{s}`; expected one of: {}",
                        stringify!($name).to_lowercase(),
                        Self::ALL.join(", ")
                    ))),
                }
            }
        }

        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                Ok(self.as_str().into())
            }
        }

        impl FromSql for $name {
            fn column_result(v: ValueRef<'_>) -> FromSqlResult<Self> {
                v.as_str()?.parse().map_err(|e| FromSqlError::Other(Box::new(e)))
            }
        }
    };
}

str_enum!(TaskStatus { Open => "open", Claimed => "claimed", Blocked => "blocked", Done => "done" });
str_enum!(AgentStatus { Active => "active", Idle => "idle", Done => "done", Failed => "failed" });
str_enum!(
    #[derive(Default)]
    Kind {
    #[default]
    Info => "info",
    Question => "question",
    NeedsDecision => "needs_decision",
    Blocked => "blocked",
    Failed => "failed",
    Done => "done",
});

impl Kind {
    /// Kinds worth a push notification when sent to the human.
    pub fn is_notable(self) -> bool {
        matches!(
            self,
            Self::NeedsDecision | Self::Blocked | Self::Failed | Self::Done
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovered_from: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub filed_by: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
    pub id: i64,
    pub created_at: i64,
    pub name: String,
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub status: AgentStatus,
    pub last_seen_at: i64,
    /// The harness process switchboard started for this agent, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i64>,
    /// Stopped by the usage limit: resumes on its own at this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_until: Option<i64>,
}

impl Agent {
    /// The status to show people: `paused` for an idle agent waiting out
    /// the usage limit.
    pub fn state(&self) -> &'static str {
        if self.paused_until.is_some() {
            "paused"
        } else {
            self.status.as_str()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: i64,
    pub created_at: i64,
    pub thread_id: i64,
    #[serde(rename = "from")]
    pub from_agent: String,
    #[serde(rename = "to")]
    pub to_agent: String,
    pub kind: Kind,
    pub subject: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub refs: Value,
    pub ack_required: bool,
}

/// What `inbox` lists: enough to triage without reading every body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxEntry {
    pub id: i64,
    pub created_at: i64,
    pub thread_id: i64,
    pub from: String,
    pub to: String,
    pub kind: Kind,
    pub subject: String,
    pub preview: String,
    pub ack_required: bool,
    pub read: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lease {
    pub id: i64,
    pub created_at: i64,
    pub resource: String,
    pub holder: String,
    pub exclusive: bool,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: i64,
    pub created_at: i64,
    pub actor: String,
    pub kind: String,
    pub data: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoneResult {
    pub task: Task,
    pub released: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionContext {
    pub agent: Option<Agent>,
    pub tasks: Vec<Task>,
    pub leases: Vec<Lease>,
    pub unread: Vec<InboxEntry>,
}

/// Rows removed by [`crate::Store::prune`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pruned {
    pub events: usize,
    pub messages: usize,
    pub receipts: usize,
    pub leases: usize,
}

impl Pruned {
    pub fn total(&self) -> usize {
        self.events + self.messages + self.receipts + self.leases
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub now: i64,
    pub agents: Vec<Agent>,
    pub tasks: Vec<Task>,
    pub leases: Vec<Lease>,
    pub human_unread: usize,
    pub events: Vec<Event>,
}

// ---- operation arguments -------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdArgs {
    pub id: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendArgs {
    pub to: String,
    pub subject: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub kind: Kind,
    pub refs: Option<Value>,
    #[serde(default)]
    pub ack_required: bool,
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyArgs {
    pub id: i64,
    pub body: String,
    #[serde(default)]
    pub kind: Kind,
    pub refs: Option<Value>,
    #[serde(default)]
    pub ack_required: bool,
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileTaskArgs {
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub parent_id: Option<i64>,
    #[serde(default)]
    pub depends_on: Vec<i64>,
    pub discovered_from: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateTaskArgs {
    pub id: i64,
    pub status: Option<TaskStatus>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub branch: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseArgs {
    pub resource: String,
    #[serde(default = "default_true")]
    pub exclusive: bool,
    pub ttl_secs: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseArgs {
    pub resource: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DoneArgs {
    pub task_id: Option<i64>,
    pub summary: Option<String>,
    pub refs: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskListArgs {
    pub status: Option<TaskStatus>,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnArgs {
    pub name: Option<String>,
    pub harness: String,
    pub task_id: i64,
    pub worktree_root: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NameArgs {
    pub name: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPidArgs {
    pub name: String,
    pub pid: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetStatusArgs {
    pub status: AgentStatus,
    pub session_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionArgs {
    pub session_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkReadArgs {
    #[serde(default)]
    pub mark_read: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathArgs {
    pub path: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdsArgs {
    pub ids: Vec<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditArgs {
    pub path: String,
    /// Lock the file for the editor if nobody holds it.
    #[serde(default)]
    pub lock: bool,
}

/// Outcome of an agent's intent to edit a file.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct EditCheck {
    /// Another agent's exclusive lease covering the file.
    pub blocked: Option<Lease>,
    /// The lease just taken on the file for the editor.
    pub locked: Option<String>,
}

fn default_true() -> bool {
    true
}
