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
    /// Where the account stands against its plan's usage limits.
    Limit(Limit),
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
        Some("rate_limit_event") => Limit::parse(&e["rate_limit_info"])
            .map(Entry::Limit)
            .into_iter()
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

/// A `rate_limit_event`: the account's standing against its plan's usage
/// windows, as the API reported it on the agent's latest request.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limit {
    /// The account is out of usage: requests are refused until `resets_at`.
    pub rejected: bool,
    /// When the binding window resets, in Unix seconds.
    pub resets_at: Option<i64>,
    /// How much of the five-hour and weekly windows is used, 0 to 1.
    pub five_hour: Option<f64>,
    pub seven_day: Option<f64>,
}

impl Limit {
    fn parse(info: &Value) -> Option<Self> {
        let status = info["status"].as_str()?;
        let window = |w: &str| info["unifiedWindows"][w]["utilization"].as_f64();
        Some(Self {
            rejected: status == "rejected",
            resets_at: info["resetsAt"].as_i64(),
            five_hour: window("five_hour"),
            seven_day: window("seven_day"),
        })
    }

    /// Refused at `now`: when the limit lifts, if it has not yet.
    pub fn blocked_until(&self, now: i64) -> Option<i64> {
        let until = self.resets_at?;
        (self.rejected && until > now).then_some(until)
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

/// What an agent's runs have used. Each run ends in a `result` event with
/// that run's cost (resumed runs report their own, not a running total).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub usd: f64,
    pub runs: u32,
    /// The latest usage-limit report in the log.
    pub limit: Option<Limit>,
}

impl Usage {
    fn add(&mut self, line: &str) {
        // Cheap test first: logs are mostly other events.
        if !line.contains("\"result\"") && !line.contains("\"rate_limit_event\"") {
            return;
        }
        for e in parse(line, None) {
            match e {
                Entry::Result { cost_usd, .. } => {
                    self.usd += cost_usd;
                    self.runs += 1;
                }
                Entry::Limit(l) => self.limit = Some(l),
                _ => {}
            }
        }
    }
}

/// Everything the agent logged at `log` has used so far.
pub fn usage(log: &Path) -> Usage {
    let mut s = Usage::default();
    if let Ok(f) = File::open(log) {
        for line in BufReader::new(f).lines().map_while(Result::ok) {
            s.add(&line);
        }
    }
    s
}

/// Tracks spend across many logs, reading only what was appended since the
/// last look, so the dashboard can refresh it every second.
#[derive(Default)]
pub struct Meter {
    seen: std::collections::HashMap<std::path::PathBuf, (u64, Usage)>,
}

impl Meter {
    pub fn usage(&mut self, log: &Path) -> Usage {
        let (offset, spend) = self.seen.entry(log.to_owned()).or_default();
        let Ok(mut f) = File::open(log) else {
            return *spend;
        };
        if f.metadata().is_ok_and(|m| m.len() < *offset) {
            // Truncated or replaced: start over.
            *offset = 0;
            *spend = Usage::default();
        }
        if f.seek(SeekFrom::Start(*offset)).is_err() {
            return *spend;
        }
        let mut r = BufReader::new(f);
        let mut line = String::new();
        // Only whole lines: a partly written one is read next time.
        while r.read_line(&mut line).is_ok_and(|n| n > 0) && line.ends_with('\n') {
            *offset += line.len() as u64;
            spend.add(&line);
            line.clear();
        }
        *spend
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
                Entry::Limit(l) if l.rejected => writeln!(
                    out,
                    "── usage limit reached{} ──\n",
                    l.resets_at.map_or(String::new(), |t| format!(
                        ", resets at {}",
                        switchboard_core::utc_hhmm(t)
                    ))
                )?,
                Entry::Limit(_) => {}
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
        let one = Usage {
            usd: 0.4213,
            runs: 1,
            limit: None,
        };
        assert_eq!(usage(&log), one);
        let mut meter = Meter::default();
        assert_eq!(meter.usage(&log), one);
        // Appended runs add up; a partly written line waits.
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        use std::io::Write as _;
        f.write_all(
            concat!(
                r#"{"type":"result","subtype":"success","num_turns":2,"total_cost_usd":0.1}"#,
                "\n",
                r#"{"type":"result","#
            )
            .as_bytes(),
        )
        .unwrap();
        let two = meter.usage(&log);
        assert_eq!(two.runs, 2);
        assert!((two.usd - 0.5213).abs() < 1e-9);
        f.write_all(
            concat!(
                r#""subtype":"success","num_turns":1,"total_cost_usd":0.05}"#,
                "\n"
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(meter.usage(&log).runs, 3);
        assert_eq!(usage(&log).runs, 3);
        let _ = std::fs::remove_file(log);
    }

    #[test]
    fn usage_limit_reports() {
        let event = |status: &str, resets: i64| {
            format!(
                r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"{status}","resetsAt":{resets},"rateLimitType":"five_hour","unifiedWindows":{{"five_hour":{{"utilization":0.97,"resetsAt":{resets},"status":"{status}"}},"seven_day":{{"utilization":0.4}}}}}}}}"#
            )
        };
        let log = std::env::temp_dir().join(format!("sb-limit-{}.log", std::process::id()));
        let mut meter = Meter::default();
        std::fs::write(&log, format!("{}\n", event("allowed", 2000))).unwrap();
        let l = meter.usage(&log).limit.unwrap();
        assert_eq!(
            (l.rejected, l.five_hour, l.seven_day),
            (false, Some(0.97), Some(0.4))
        );
        assert_eq!(l.blocked_until(1000), None);

        // The latest report wins.
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(f, "{}", event("rejected", 2000)).unwrap();
        let l = meter.usage(&log).limit.unwrap();
        assert_eq!(l.blocked_until(1000), Some(2000));
        assert_eq!(l.blocked_until(2000), None, "lifted at the reset");

        let mut out = Vec::new();
        print(&log, None, false, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out, "── usage limit reached, resets at 00:33 UTC ──\n\n");
        let _ = std::fs::remove_file(&log);
    }
}
