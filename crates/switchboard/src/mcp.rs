//! Stdio MCP server exposing the agent tools.
//!
//! Implements the small subset of MCP a tool server needs (initialize,
//! ping, tools/list, tools/call) over newline-delimited JSON-RPC, and
//! forwards each tool call to the daemon as the session's agent.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use anyhow::Result;
use serde_json::{Value, json};

use crate::client::Client;

const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

pub struct Server {
    agent: Option<String>,
    home: PathBuf,
    client: Option<Client>,
    /// False for a plugin server in a session that does not join: it then
    /// offers no tools, so it costs the session nothing.
    joined: bool,
}

impl Server {
    pub fn new(agent: Option<String>, home: PathBuf) -> Self {
        Self {
            agent,
            home,
            client: None,
            joined: true,
        }
    }

    /// The server the Claude Code plugin starts in every session.
    pub fn plugin(identity: Option<String>, home: PathBuf) -> Self {
        let joined = identity.is_some();
        Self {
            joined,
            ..Self::new(identity, home)
        }
    }

    pub fn serve(mut self) -> Result<()> {
        let stdin = io::stdin().lock();
        let mut stdout = io::stdout().lock();
        for line in stdin.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let reply = match serde_json::from_str::<Value>(&line) {
                Ok(msg) => self.handle(&msg),
                Err(e) => Some(rpc_error(Value::Null, -32700, &format!("parse error: {e}"))),
            };
            if let Some(r) = reply {
                writeln!(stdout, "{r}")?;
                stdout.flush()?;
            }
        }
        Ok(())
    }

    /// Answer one JSON-RPC message; notifications get no reply.
    pub fn handle(&mut self, msg: &Value) -> Option<Value> {
        let id = msg.get("id")?.clone();
        let method = msg["method"].as_str().unwrap_or_default();
        let result = match method {
            "initialize" => {
                let asked = msg["params"]["protocolVersion"]
                    .as_str()
                    .unwrap_or_default();
                let version = PROTOCOL_VERSIONS
                    .iter()
                    .find(|v| **v == asked)
                    .unwrap_or(&PROTOCOL_VERSIONS[0]);
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "switchboard", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "Coordinate with other agents and the human: check `inbox`, \
                        take work with `tasks_ready` and `claim`, `lease` a directory to reserve \
                        an area (files you edit are locked for you), and call `done` when your work is delivered.",
                })
            }
            "ping" => json!({}),
            "tools/list" if self.joined => json!({ "tools": tools() }),
            "tools/list" => json!({ "tools": [] }),
            "tools/call" => self.call_tool(&msg["params"]),
            _ => {
                return Some(rpc_error(
                    id,
                    -32601,
                    &format!("method not found: {method}"),
                ));
            }
        };
        Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    fn call_tool(&mut self, params: &Value) -> Value {
        let name = params["name"].as_str().unwrap_or_default();
        let args = params.get("arguments").cloned().unwrap_or(Value::Null);
        match self.forward(name, args) {
            Ok(mut v) => {
                // The agent knows its task: echo only its id.
                if name == "done" {
                    v["task"] = v["task"]["id"].clone();
                }
                let me = self.agent.as_deref().unwrap_or_default();
                let text = crate::lean::lean(v, me, unix_now()).to_string();
                json!({ "content": [{ "type": "text", "text": text }] })
            }
            Err(e) => {
                json!({ "content": [{ "type": "text", "text": format!("{e:#}") }], "isError": true })
            }
        }
    }

    fn forward(&mut self, name: &str, args: Value) -> Result<Value> {
        if !switchboard_core::api::AGENT_TOOLS.contains(&name) {
            anyhow::bail!("unknown tool `{name}`");
        }
        let client = match &mut self.client {
            Some(c) => c,
            None => {
                let agent = self.agent.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "no agent identity: start this session with `switchboard spawn`, \
                         or set SWITCHBOARD_AGENT in the MCP server's environment"
                    )
                })?;
                self.client.insert(Client::connect(&self.home, agent)?)
            }
        };
        let result = client.call(name, args);
        if result.is_err() {
            // The connection may be dead; reconnect on the next call.
            self.client = None;
        }
        result
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties, "required": required },
    })
}

/// Tool schemas. Names and argument names are a stable interface.
pub fn tools() -> Vec<Value> {
    let id = json!({ "type": "integer", "description": "Message id" });
    let kind = json!({
        "type": "string",
        "enum": ["info", "question", "needs_decision", "blocked", "failed", "done"],
        "description": "Default info: read when the recipient next works; it does not wake an idle agent. Use question (or ack) when you need them to act. needs_decision, blocked, failed and done push to the human's phone",
    });
    let refs =
        json!({ "description": "Paths, task ids, commit shas, PR urls: references, not payloads" });
    let ack =
        json!({ "type": "boolean", "description": "Keep it in the recipient's inbox until acked" });
    let key = json!({ "type": "string", "description": "Retries with the same key send once" });
    let body = json!({ "type": "string", "description": "At most 10,000 characters" });
    vec![
        tool(
            "inbox",
            "List your unread mail and mail awaiting your ack.",
            json!({}),
            &[],
        ),
        tool(
            "read",
            "Read a message in full and mark it read.",
            json!({ "id": id }),
            &["id"],
        ),
        tool(
            "send",
            "Send mail to an agent, `human`, or `topic:<name>`.",
            json!({
                "to": { "type": "string" },
                "subject": { "type": "string" },
                "body": body, "kind": kind, "refs": refs,
                "ack_required": ack, "idempotency_key": key,
            }),
            &["to", "subject"],
        ),
        tool(
            "reply",
            "Reply to a message's sender in its thread.",
            json!({
                "id": id, "body": body, "kind": kind, "refs": refs,
                "ack_required": ack, "idempotency_key": key,
            }),
            &["id", "body"],
        ),
        tool(
            "ack",
            "Acknowledge a message.",
            json!({ "id": id }),
            &["id"],
        ),
        tool(
            "tasks_ready",
            "List open tasks whose dependencies are done.",
            json!({}),
            &[],
        ),
        tool(
            "claim",
            "Claim an open, ready task.",
            json!({ "id": { "type": "integer", "description": "Task id" } }),
            &["id"],
        ),
        tool(
            "update_task",
            "Change a task's status, title, body or branch.",
            json!({
                "id": { "type": "integer" },
                "status": { "type": "string", "enum": ["open", "blocked", "done"] },
                "title": { "type": "string" },
                "body": { "type": "string" },
                "branch": { "type": "string" },
            }),
            &["id"],
        ),
        tool(
            "file_task",
            "File a new task, e.g. work you discovered. discovered_from defaults to your task.",
            json!({
                "title": { "type": "string" },
                "body": { "type": "string" },
                "parent_id": { "type": "integer" },
                "depends_on": { "type": "array", "items": { "type": "integer" } },
                "discovered_from": { "type": "integer" },
            }),
            &["title"],
        ),
        tool(
            "lease",
            "Take or renew a lease. Exclusive path leases block other agents' edits.",
            json!({
                "resource": { "type": "string", "description": "path:<glob> relative to the repo root (e.g. path:src/db/**) or port:<n>" },
                "exclusive": { "type": "boolean", "description": "Default true" },
                "ttl_secs": { "type": "integer", "description": "Default 1800. Renewed automatically while you keep working" },
            }),
            &["resource"],
        ),
        tool(
            "release",
            "Release a lease, or all of yours if resource is omitted.",
            json!({ "resource": { "type": "string" } }),
            &[],
        ),
        tool(
            "done",
            "Mark your task done, release your leases and notify its filer. Call it last: your session ends.",
            json!({
                "task_id": { "type": "integer", "description": "Defaults to your claimed task" },
                "summary": body, "refs": refs,
            }),
            &[],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_exactly_the_agent_tools() {
        let names: Vec<String> = tools()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, switchboard_core::api::AGENT_TOOLS);
    }

    #[test]
    fn handshake_and_errors() {
        let mut s = Server::new(None, PathBuf::from("/nonexistent"));
        let init = s
            .handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}))
            .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(
            s.handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                .is_none()
        );
        let missing = s
            .handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "nope"}))
            .unwrap();
        assert_eq!(missing["error"]["code"], -32601);
        let call = s
            .handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "inbox"}}))
            .unwrap();
        assert_eq!(call["result"]["isError"], true);
        assert!(
            call["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("SWITCHBOARD_AGENT")
        );
    }
}
