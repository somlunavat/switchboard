//! Claude Code hook handlers: `switchboard hook <event>` reads the hook's JSON on
//! stdin and prints the hook response on stdout.
//!
//! Hooks act only for sessions started as an agent (`SWITCHBOARD_AGENT` set),
//! or, run from the Claude Code plugin (`--plugin`), for sessions that
//! `plugin::identity` lets join. Any other session passes straight through.

use std::env;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use anyhow::Result;
use clap::ValueEnum;
use serde_json::{Value, json};
use switchboard_core::model::{EditCheck, InboxEntry, Lease, Message, SessionContext};
use switchboard_core::{MAX_BODY_CHARS, utc_hhmm};

use crate::client::Client;
use crate::config::Config;
use crate::paths;

/// Default Stop-hook wait for headless agents; the hook timeout is 600s.
const DEFAULT_STOP_WAIT_SECS: u64 = 540;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Event {
    SessionStart,
    PostToolUse,
    PreToolUse,
    Stop,
}

pub fn run(event: Event, plugin: bool) -> Result<()> {
    let agent = if plugin {
        crate::plugin::identity()
    } else {
        env::var("SWITCHBOARD_AGENT").ok().filter(|a| !a.is_empty())
    };
    let Some(agent) = agent else {
        return Ok(());
    };
    let mut raw = String::new();
    io::stdin().read_to_string(&mut raw)?;
    let input: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let home = paths::home()?;
    let mut client = Client::connect(&home, &agent)?;
    let output = match event {
        Event::SessionStart => session_start(&mut client, &agent, &input, plugin)?,
        Event::PostToolUse => post_tool_use(&mut client, &input)?,
        Event::PreToolUse => pre_tool_use(&mut client, &input)?,
        Event::Stop => stop(&mut client, &input, || Client::connect(&home, &agent))?,
    };
    if let Some(out) = output {
        println!("{out}");
    }
    Ok(())
}

fn context(event: &str, text: String) -> Value {
    json!({ "hookSpecificOutput": { "hookEventName": event, "additionalContext": text } })
}

/// `lead` is a session the human runs through the plugin: it directs agents
/// rather than working the queue, so it is not told to claim tasks.
fn session_start(
    client: &mut Client,
    agent: &str,
    input: &Value,
    lead: bool,
) -> Result<Option<Value>> {
    let ctx: SessionContext = client.get(
        "session_context",
        json!({ "session_id": input["session_id"].as_str() }),
    )?;
    // A spawned agent's prompt already says who it is, its branch and its
    // task: on its first start, add only what the prompt can't know.
    // Resumed and compacted sessions get everything again.
    let first_start = !lead
        && env::var("SWITCHBOARD_HEADLESS").is_ok_and(|v| v == "1")
        && input["source"] == "startup";
    if first_start {
        let mut lines = Vec::new();
        if !ctx.leases.is_empty() {
            lines.push(format!("Leases you hold: {}", lease_list(&ctx.leases)));
        }
        if !ctx.unread.is_empty() {
            lines.push(format!("Unread mail: {}", mail_list(&ctx.unread)));
        }
        return Ok((!lines.is_empty()).then(|| context("SessionStart", lines.join("\n"))));
    }
    let mut lines = vec![if lead {
        format!(
            "You are `{agent}`, the human's session; coding agents work here in parallel. \
             Use the switchboard MCP tools to answer their mail, file tasks for them and \
             lease files they may also edit."
        )
    } else {
        format!(
            "You are agent `{agent}`, coordinated by switchboard: use its MCP tools to \
             talk to other agents and the human."
        )
    }];
    if let Some(a) = &ctx.agent
        && let (Some(branch), Some(wt)) = (&a.branch, &a.worktree_path)
    {
        lines.push(format!("Branch: {branch} (worktree {wt})"));
    }
    for t in &ctx.tasks {
        lines.push(format!("Your task #{}: {}", t.id, t.title));
        if !t.body.is_empty() {
            lines.push(t.body.clone());
        }
    }
    if ctx.tasks.is_empty() && !lead {
        lines.push("You hold no task; call `tasks_ready` and `claim` one.".into());
    }
    if !ctx.leases.is_empty() {
        lines.push(format!(
            "Leases you hold (renewed while you work): {}",
            lease_list(&ctx.leases)
        ));
    }
    if !ctx.unread.is_empty() {
        lines.push(format!("Unread mail: {}", mail_list(&ctx.unread)));
    }
    Ok(Some(context("SessionStart", lines.join("\n"))))
}

fn post_tool_use(client: &mut Client, input: &Value) -> Result<Option<Value>> {
    let mail: Vec<Message> = client.get("heartbeat", Value::Null)?;
    let mut out = json!({ "hookEventName": "PostToolUse" });
    if !mail.is_empty() {
        let summary = mail
            .iter()
            .map(|m| {
                format!(
                    "#{} from {} [{}] \"{}\"",
                    m.id, m.from_agent, m.kind, m.subject
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        out["additionalContext"] = json!(format!(
            "switchboard: new mail: {summary}. Call `read` to open it."
        ));
    }
    // A headless agent that reported `done` with no mail waiting is
    // finished: go idle now, as the Stop hook would, and end the session
    // rather than spend a call on a closing summary. Mail wakes it later.
    if mail.is_empty()
        && input["tool_name"] == "mcp__switchboard__done"
        && env::var("SWITCHBOARD_HEADLESS").is_ok_and(|v| v == "1")
        && !tool_failed(&input["tool_response"])
    {
        client.call(
            "set_status",
            json!({ "status": "idle", "session_id": input["session_id"].as_str() }),
        )?;
        return Ok(Some(
            json!({ "continue": false, "stopReason": "switchboard: task done" }),
        ));
    }
    // Only agents switchboard started: the human's own sessions see all.
    if env::var_os("SWITCHBOARD_WORKTREE").is_some()
        && let Some(trimmed) = trim_bash_output(input)
    {
        out["updatedToolOutput"] = trimmed;
    }
    Ok(
        (out.as_object().is_some_and(|o| o.len() > 1))
            .then(|| json!({ "hookSpecificOutput": out })),
    )
}

/// Whether an MCP tool's response is an error result.
fn tool_failed(response: &Value) -> bool {
    response["isError"] == true
}

/// Output longer than this many characters is cut even when its lines fit:
/// about 10k tokens.
const MAX_OUTPUT_CHARS: usize = 40_000;
/// Below this many lines, output is never trimmed, so short output does not
/// pay for reading the config.
const MIN_TRIM_LINES: usize = 50;

/// A Bash result with long stdout or stderr cut to its start and end, or
/// None if nothing needs cutting. Every agent turn re-reads what earlier
/// tools returned, so a 5,000-line test log costs on every later turn.
fn trim_bash_output(input: &Value) -> Option<Value> {
    if input["tool_name"] != "Bash" || prints_files(input["tool_input"]["command"].as_str()) {
        return None;
    }
    let response = input["tool_response"].as_object()?;
    let long = |k: &str| {
        response
            .get(k)
            .and_then(Value::as_str)
            .is_some_and(|s| s.len() > MAX_OUTPUT_CHARS || s.lines().count() > MIN_TRIM_LINES)
    };
    if !long("stdout") && !long("stderr") {
        return None;
    }
    let max_lines = Config::current().unwrap_or_default().max_output_lines();
    if max_lines == 0 {
        return None;
    }
    let mut out = response.clone();
    let mut changed = false;
    for k in ["stdout", "stderr"] {
        if let Some(t) = response
            .get(k)
            .and_then(Value::as_str)
            .and_then(|s| trim(s, max_lines))
        {
            out.insert(k.to_owned(), json!(t));
            changed = true;
        }
    }
    changed.then_some(Value::Object(out))
}

/// Whether `command` prints files (`cat`, `head`, `sed -n`…): the agent
/// asked for those lines, and cutting them only makes it ask again.
fn prints_files(command: Option<&str>) -> bool {
    let Some(first) = command.and_then(|c| {
        c.split_whitespace()
            .find(|w| !(w.contains('=') && !w.starts_with('=')))
    }) else {
        return false;
    };
    matches!(first, "cat" | "head" | "sed" | "nl" | "bat" | "awk")
}

/// `text` cut to its first quarter and last three quarters of `max_lines`
/// (compile errors come first, test summaries last), then to
/// `MAX_OUTPUT_CHARS`. None if it already fits.
fn trim(text: &str, max_lines: usize) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = if lines.len() > max_lines {
        let head = max_lines / 4;
        let tail = max_lines - head;
        format!(
            "{}\n[switchboard: {} lines cut to save context; rerun piped through grep, head or tail to see them]\n{}",
            lines[..head].join("\n"),
            lines.len() - head - tail,
            lines[lines.len() - tail..].join("\n")
        )
    } else {
        text.to_owned()
    };
    if out.len() > MAX_OUTPUT_CHARS {
        let cut = |i: usize| {
            (0..=i)
                .rev()
                .find(|&j| out.is_char_boundary(j))
                .unwrap_or(0)
        };
        let head = cut(MAX_OUTPUT_CHARS / 4);
        let tail = cut(out.len() - (MAX_OUTPUT_CHARS - MAX_OUTPUT_CHARS / 4));
        out = format!(
            "{}\n[switchboard: {} characters cut to save context]\n{}",
            &out[..head],
            tail - head,
            &out[tail..]
        );
    }
    (out != text).then_some(out)
}

fn pre_tool_use(client: &mut Client, input: &Value) -> Result<Option<Value>> {
    let tool_input = &input["tool_input"];
    let Some(file) = tool_input["file_path"]
        .as_str()
        .or_else(|| tool_input["notebook_path"].as_str())
    else {
        return Ok(None);
    };
    let cwd = input["cwd"].as_str().map(PathBuf::from);
    let Some(rel) = repo_relative(Path::new(file), cwd.as_deref()) else {
        return Ok(None);
    };
    // A broken config must not stop edits: fall back to the default list.
    let lock = !Config::current().unwrap_or_default().is_shared(&rel);
    let check: EditCheck = client.get("edit", json!({ "path": rel, "lock": lock }))?;
    Ok(check.blocked.map(|l| {
        json!({ "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": format!(
                "`{rel}` is leased exclusively by `{}` ({}) until {}. \
                 Message them with `send`, or work on something else.",
                l.holder, l.resource, utc_hhmm(l.expires_at)
            ),
        }})
    }))
}

fn stop(
    client: &mut Client,
    input: &Value,
    reconnect: impl Fn() -> Result<Client>,
) -> Result<Option<Value>> {
    let headless = env::var("SWITCHBOARD_HEADLESS").is_ok_and(|v| v == "1");
    let looping = input["stop_hook_active"].as_bool().unwrap_or(false);
    // Only a headless agent's first stop waits. A continuation stop, or an
    // interactive session, just picks up mail that is already there.
    let mail: Vec<Message> = if headless && !looping {
        let wait = env::var("SWITCHBOARD_STOP_WAIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_STOP_WAIT_SECS);
        match client.get("wait_mail", json!({ "timeout_secs": wait })) {
            Ok(mail) => mail,
            // The daemon went away mid-wait (e.g. restarted). Reconnect,
            // which restarts it, and fall through to a plain check so the
            // agent is still marked idle and can be resumed by mail.
            Err(e) => {
                eprintln!("switchboard hook: mail wait interrupted ({e:#}); reconnecting");
                *client = reconnect()?;
                client.get("new_mail", json!({ "mark_read": true }))?
            }
        }
    } else {
        client.get("new_mail", json!({ "mark_read": true }))?
    };
    if !mail.is_empty() {
        return Ok(Some(
            json!({ "decision": "block", "reason": format_mail(&mail) }),
        ));
    }
    if headless {
        // The session ends now; the daemon resumes it when mail arrives.
        client.call(
            "set_status",
            json!({ "status": "idle", "session_id": input["session_id"].as_str() }),
        )?;
    }
    Ok(None)
}

/// Mail in full for the Stop hook's reason, within the hook output cap.
fn format_mail(mail: &[Message]) -> String {
    mail_in_full(
        "switchboard: new mail arrived. Handle it before you stop.\n",
        mail,
    )
}

/// `header`, then each message in full, within the hook output cap.
pub(crate) fn mail_in_full(header: &str, mail: &[Message]) -> String {
    let budget = MAX_BODY_CHARS - 500;
    let mut out = String::from(header);
    for (i, m) in mail.iter().enumerate() {
        let mut block = format!(
            "\n#{} from {} [{}] \"{}\"\n{}\n",
            m.id, m.from_agent, m.kind, m.subject, m.body
        );
        if !m.refs.is_null() {
            block.push_str(&format!("refs: {}\n", m.refs));
        }
        if m.ack_required {
            block.push_str(&format!("(ack required: call `ack` with id {})\n", m.id));
        }
        if out.chars().count() + block.chars().count() > budget {
            let rest: Vec<String> = mail[i..].iter().map(|m| format!("#{}", m.id)).collect();
            out.push_str(&format!(
                "\nMore mail: {}. Call `read` for each.\n",
                rest.join(", ")
            ));
            break;
        }
        out.push_str(&block);
    }
    out
}

fn lease_list(leases: &[Lease]) -> String {
    leases
        .iter()
        .map(|l| {
            if l.exclusive {
                l.resource.clone()
            } else {
                format!("{} (shared)", l.resource)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The first few unread messages; the rest are a call to `inbox` away.
fn mail_list(mail: &[InboxEntry]) -> String {
    const SHOWN: usize = 3;
    let mut out = mail
        .iter()
        .take(SHOWN)
        .map(|m| format!("#{} from {} [{}] \"{}\"", m.id, m.from, m.kind, m.subject))
        .collect::<Vec<_>>()
        .join("; ");
    if mail.len() > SHOWN {
        out.push_str(&format!("; {} more, see `inbox`", mail.len() - SHOWN));
    }
    out
}

/// `file` relative to the agent's checkout root, or `None` if outside it.
fn repo_relative(file: &Path, cwd: Option<&Path>) -> Option<String> {
    let root = env::var_os("SWITCHBOARD_WORKTREE")
        .or_else(|| env::var_os("CLAUDE_PROJECT_DIR"))
        .map(PathBuf::from)
        .or_else(|| cwd.map(Path::to_path_buf))?;
    let abs = if file.is_absolute() {
        file.to_path_buf()
    } else {
        cwd.unwrap_or(&root).join(file)
    };
    let rel = lexical_normalize(&abs)
        .strip_prefix(lexical_normalize(&root))
        .ok()?
        .to_string_lossy()
        .into_owned();
    (!rel.is_empty()).then_some(rel)
}

fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths() {
        let root = Path::new("/w/agent-1");
        // SAFETY: tests in this module don't read env concurrently with writes
        // elsewhere; SWITCHBOARD_WORKTREE is only read here.
        unsafe { env::set_var("SWITCHBOARD_WORKTREE", root) };
        assert_eq!(
            repo_relative(Path::new("/w/agent-1/src/x.rs"), None).as_deref(),
            Some("src/x.rs")
        );
        assert_eq!(
            repo_relative(Path::new("../agent-1/src/../lib.rs"), Some(root)).as_deref(),
            Some("lib.rs")
        );
        assert_eq!(repo_relative(Path::new("/elsewhere/x.rs"), None), None);
    }

    #[test]
    fn stop_reason_respects_cap() {
        let m = |id| Message {
            id,
            created_at: 0,
            thread_id: id,
            from_agent: "a".into(),
            to_agent: "b".into(),
            kind: switchboard_core::model::Kind::Info,
            subject: "s".into(),
            body: "x".repeat(4000),
            refs: Value::Null,
            ack_required: true,
        };
        let out = format_mail(&[m(1), m(2), m(3)]);
        assert!(out.chars().count() <= MAX_BODY_CHARS);
        assert!(out.contains("More mail: #3"));
        assert!(out.contains("call `ack` with id 1"));
    }

    #[test]
    fn printed_files_are_never_trimmed() {
        assert!(prints_files(Some("cat app/server.py")));
        assert!(prints_files(Some("LC_ALL=C sed -n 1,400p big.rs")));
        assert!(!prints_files(Some("cargo test")));
        assert!(!prints_files(None));
        let long = (0..500).map(|i| format!("line {i}\n")).collect::<String>();
        let input = |cmd: &str| {
            json!({"tool_name": "Bash", "tool_input": {"command": cmd},
                   "tool_response": {"stdout": long, "stderr": ""}})
        };
        assert!(trim_bash_output(&input("cat big.txt")).is_none());
    }

    #[test]
    fn long_output_keeps_its_start_and_end() {
        let text: String = (1..=1000).map(|i| format!("line {i}\n")).collect();
        let t = trim(&text, 200).unwrap();
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines.len(), 201);
        assert_eq!((lines[0], lines[49]), ("line 1", "line 50"));
        assert!(lines[50].contains("800 lines cut"), "{}", lines[50]);
        assert_eq!((lines[51], lines[200]), ("line 851", "line 1000"));
        assert_eq!(trim("short\noutput\n", 200), None);

        // A few enormous lines are cut by characters, on char boundaries.
        let wide = "é".repeat(30_000);
        let t = trim(&wide, 200).unwrap();
        assert!(t.len() < MAX_OUTPUT_CHARS + 100 && t.contains("characters cut"));

        let input = |stdout: &str| json!({"tool_name": "Bash", "tool_response": {"stdout": stdout, "stderr": "", "interrupted": false, "isImage": false}});
        let out = trim_bash_output(&input(&text)).unwrap();
        assert!(out["stdout"].as_str().unwrap().contains("lines cut"));
        assert_eq!(out["interrupted"], false, "the rest of the result is kept");
        assert!(trim_bash_output(&input("ok\n")).is_none());
        let mut read = input(&text);
        read["tool_name"] = json!("Read");
        assert!(trim_bash_output(&read).is_none(), "only Bash output");
    }
}
