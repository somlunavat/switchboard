//! The request surface of the daemon. Every caller (CLI, MCP server, hooks)
//! sends `{agent, op, args}` and gets a [`Response`] back.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::model::*;
use crate::{HUMAN, Result, Store};

/// Operations exposed to agents as MCP tools. Names and arguments are stable.
pub const AGENT_TOOLS: &[&str] = &[
    "inbox",
    "read",
    "send",
    "reply",
    "ack",
    "tasks_ready",
    "claim",
    "update_task",
    "file_task",
    "lease",
    "release",
    "done",
];

#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    pub agent: String,
    pub op: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub result: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl From<Result<Value>> for Response {
    fn from(r: Result<Value>) -> Self {
        match r {
            Ok(result) => Self {
                ok: true,
                result,
                error: None,
            },
            Err(e) => Self {
                ok: false,
                result: Value::Null,
                error: Some(e.to_string()),
            },
        }
    }
}

fn args<T: DeserializeOwned>(v: Value) -> Result<T> {
    let v = if v.is_null() { json!({}) } else { v };
    Ok(serde_json::from_value(v)?)
}

fn to<T: Serialize>(v: T) -> Result<Value> {
    Ok(serde_json::to_value(v)?)
}

/// Run one operation as `agent`.
pub fn dispatch(store: &mut Store, agent: &str, op: &str, a: Value) -> Result<Value> {
    store.touch_agent(agent)?;
    match op {
        // agent tools
        "inbox" => to(store.inbox(agent, args::<MarkReadArgs>(a)?.mark_read)?),
        "read" => to(store.read(agent, args::<IdArgs>(a)?.id)?),
        "send" => to(store.send(agent, args(a)?)?),
        "reply" => to(store.reply(agent, args(a)?)?),
        "ack" => store.ack(agent, args::<IdArgs>(a)?.id),
        "tasks_ready" => to(store.tasks(&TaskListArgs {
            ready: true,
            ..Default::default()
        })?),
        "claim" => to(store.claim(agent, args::<IdArgs>(a)?.id)?),
        "update_task" => to(store.update_task(agent, args(a)?)?),
        "file_task" => to(store.file_task(agent, args(a)?)?),
        "lease" => to(store.lease(agent, args(a)?)?),
        "release" => store.release(agent, args(a)?),
        "done" => to(store.done(agent, args(a)?)?),

        // human CLI
        "task_list" => to(store.tasks(&args(a)?)?),
        "task_show" => to(store.task(args::<IdArgs>(a)?.id)?),
        "lease_list" => to(store.leases(None)?),
        "status" => to(store.status()?),
        "spawn_prepare" => {
            let (agent, task) = store.spawn_prepare(args(a)?)?;
            Ok(json!({ "agent": agent, "task": task }))
        }
        "spawn_abort" => {
            store.spawn_abort(&args::<NameArgs>(a)?.name)?;
            Ok(Value::Null)
        }
        "agent_show" => to(store.agent(&args::<NameArgs>(a)?.name)?),
        "task_queue" => {
            let a: IdsArgs = args(a)?;
            to(store.queue(&a.ids)?)
        }
        "agent_attach" => to(store.attach_agent(&args::<NameArgs>(a)?.name)?),
        "agent_detach" => {
            store.detach_agent(&args::<NameArgs>(a)?.name)?;
            Ok(Value::Null)
        }
        "agent_reap" => {
            store.reap_agent(&args::<NameArgs>(a)?.name)?;
            Ok(Value::Null)
        }
        "agent_pid" => {
            let a: AgentPidArgs = args(a)?;
            store.set_agent_pid(&a.name, a.pid)?;
            Ok(Value::Null)
        }

        // hooks
        "session_context" => to(store.session_context(agent, args(a)?)?),
        // PostToolUse: the agent is working, so keep its leases alive and
        // report mail it has not seen.
        "heartbeat" => {
            store.renew_leases(agent)?;
            to(store.new_mail(agent, false)?)
        }
        "new_mail" => to(store.new_mail(agent, args::<MarkReadArgs>(a)?.mark_read)?),
        "check_edit" => to(store.check_edit(agent, &args::<PathArgs>(a)?.path)?),
        "edit" => {
            let a: EditArgs = args(a)?;
            to(store.edit(agent, &a.path, a.lock)?)
        }
        "set_status" if agent != HUMAN => to(store.set_agent_status(agent, args(a)?)?),

        _ => Err(crate::Error::Invalid(format!("unknown operation `{op}`"))),
    }
}
