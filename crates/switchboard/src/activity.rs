//! What agents are doing, read from their logs. Headless agents run with
//! `--output-format stream-json`, so each log line is a JSON event: the
//! assistant's text and tool calls, and a `result` at the end of each run.
//! Lines that are not JSON (setup output, stderr) are kept as they are.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;

/// How much of a log's end to read for an agent's latest activity.
const TAIL_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    /// What the agent said.
    Text(String),
    /// A tool call, summarized: `Edit src/lib.rs`, `Bash cargo test`.
    Tool(String),
    /// The end of a run.
    Result { ok: bool, turns: u64, cost_usd: f64 },
    /// A line that is not a stream-json event.
    Raw(String),
}

/// The entries in one log line; events that matter to nobody (init, hook
/// progress, tool results) yield none.
pub fn parse(line: &str, worktree: Option<&str>) -> Vec<Entry> {
    let Ok(e) = serde_json::from_str::<Value>(line) else {
        let line = line.trim_end();
        return if line.is_empty() {
            Vec::new()
        } else {
            vec![Entry::Raw(line.to_owned())]
        };
    };
    match e["type"].as_str() {
        Some("assistant") => e["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| match c["type"].as_str()? {
                "text" => {
                    let t = c["text"].as_str()?.trim();
                    (!t.is_empty()).then(|| Entry::Text(t.to_owned()))
                }
                "tool_use" => Some(Entry::Tool(tool(
                    c["name"].as_str()?,
                    &c["input"],
                    worktree,
                ))),
                _ => None,
            })
            .collect(),
        Some("result") => vec![Entry::Result {
            ok: e["subtype"] == "success" && e["is_error"] != true,
            turns: e["num_turns"].as_u64().unwrap_or(0),
            cost_usd: e["total_cost_usd"].as_f64().unwrap_or(0.0),
        }],
        Some(_) => Vec::new(),
        // JSON, but not an event: show it.
        None => vec![Entry::Raw(line.trim_end().to_owned())],
    }
}

/// `name` and the input that says what the call is about.
fn tool(name: &str, input: &Value, worktree: Option<&str>) -> String {
    let name = name
        .strip_prefix("mcp__switchboard__")
        .or_else(|| name.strip_prefix("mcp__plugin_switchboard_switchboard__"))
        .unwrap_or(name);
    let arg = [
        "file_path",
        "notebook_path",
        "command",
        "pattern",
        "url",
        "query",
        "description",
        "to",
        "id",
        "resource",
        "summary",
    ]
    .iter()
    .find_map(|k| match &input[*k] {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(format!("#{n}")),
        _ => None,
    })
    .unwrap_or_default();
    let arg = match worktree {
        Some(wt) => arg
            .strip_prefix(wt)
            .map_or(arg.clone(), |r| r.trim_start_matches('/').to_owned()),
        None => arg,
    };
    let arg = first_line(&arg, 80);
    if arg.is_empty() {
        name.to_owned()
    } else {
        format!("{name} {arg}")
    }
}

pub fn first_line(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or_default();
    if line.chars().count() > max || s.lines().nth(1).is_some() {
        format!("{}…", line.chars().take(max).collect::<String>())
    } else {
        line.to_owned()
    }
}

/// The agent's latest text or tool call, from the end of its log.
pub fn latest(log: &Path, worktree: Option<&str>) -> Option<String> {
    let mut f = File::open(log).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))
        .ok()?;
    let mut tail = String::new();
    f.take(TAIL_BYTES).read_to_string(&mut tail).ok()?;
    tail.lines().rev().find_map(|l| {
        parse(l, worktree).into_iter().rev().find_map(|e| match e {
            Entry::Tool(t) => Some(t),
            Entry::Text(t) => Some(first_line(&t, 80)),
            _ => None,
        })
    })
}

/// Print a log readably, then with `follow` keep printing what is appended.
pub fn print(
    log: &Path,
    worktree: Option<&str>,
    follow: bool,
    out: &mut impl io::Write,
) -> Result<()> {
    let f = File::open(log).with_context(|| format!("no log at {}", log.display()))?;
    let mut r = BufReader::new(f);
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            if !follow {
                return Ok(());
            }
            out.flush()?;
            thread::sleep(Duration::from_millis(300));
            continue;
        }
        // A partial line at the end of a growing log: wait for the rest.
        if follow && !line.ends_with('\n') {
            let mut rest = String::new();
            while !rest.ends_with('\n') {
                if r.read_line(&mut rest)? == 0 {
                    thread::sleep(Duration::from_millis(100));
                }
            }
            line.push_str(&rest);
        }
        for e in parse(&line, worktree) {
            match e {
                Entry::Text(t) => writeln!(out, "{t}\n")?,
                Entry::Tool(t) => writeln!(out, "  → {t}")?,
                Entry::Result {
                    ok,
                    turns,
                    cost_usd,
                } => writeln!(
                    out,
                    "── run {} after {turns} turns, ${cost_usd:.2} ──\n",
                    if ok { "finished" } else { "failed" }
                )?,
                Entry::Raw(l) => writeln!(out, "{l}")?,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = r#"{"type":"system","subtype":"init","session_id":"s"}
{"type":"assistant","message":{"content":[{"type":"text","text":"Reading the parser."},{"type":"tool_use","name":"Read","input":{"file_path":"/w/agent-1/src/parser.rs"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","content":"..."}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo test\necho done","description":"Run tests"}}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__switchboard__done","input":{"summary":"Parser fixed"}}]}}
setup: npm ci
{"type":"result","subtype":"success","is_error":false,"num_turns":7,"total_cost_usd":0.4213}
"#;

    #[test]
    fn parses_stream_json_and_plain_lines() {
        let all: Vec<Entry> = LOG
            .lines()
            .flat_map(|l| parse(l, Some("/w/agent-1")))
            .collect();
        assert_eq!(
            all,
            [
                Entry::Text("Reading the parser.".into()),
                Entry::Tool("Read src/parser.rs".into()),
                Entry::Tool("Bash cargo test…".into()),
                Entry::Tool("done Parser fixed".into()),
                Entry::Raw("setup: npm ci".into()),
                Entry::Result {
                    ok: true,
                    turns: 7,
                    cost_usd: 0.4213
                },
            ]
        );
    }

    #[test]
    fn latest_activity_and_printing() {
        let log = std::env::temp_dir().join(format!("sb-activity-{}.log", std::process::id()));
        std::fs::write(&log, LOG).unwrap();
        assert_eq!(
            latest(&log, Some("/w/agent-1")).as_deref(),
            Some("done Parser fixed")
        );
        let mut out = Vec::new();
        print(&log, Some("/w/agent-1"), false, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("  → Read src/parser.rs\n"), "{out}");
        assert!(
            out.contains("── run finished after 7 turns, $0.42 ──"),
            "{out}"
        );
        assert!(latest(Path::new("/nonexistent"), None).is_none());
        let _ = std::fs::remove_file(log);
    }
}
