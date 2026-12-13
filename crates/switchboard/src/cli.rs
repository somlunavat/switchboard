//! Plain-text output for the human CLI.

use std::time::{SystemTime, UNIX_EPOCH};

use switchboard_core::model::{InboxEntry, Lease, Message, Status, Task};
use switchboard_core::utc_hhmm;

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn ago(now: i64, ts: i64) -> String {
    let s = (now - ts).max(0);
    match s {
        0..60 => format!("{s}s ago"),
        60..3600 => format!("{}m ago", s / 60),
        3600..86400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

fn task_line(t: &Task) -> String {
    let mut line = format!(
        "#{:<4} {:<8} {:<12} {}",
        t.id,
        t.status,
        t.assignee.as_deref().unwrap_or("-"),
        t.title
    );
    if !t.depends_on.is_empty() {
        let deps: Vec<String> = t.depends_on.iter().map(|d| format!("#{d}")).collect();
        line.push_str(&format!("  (after {})", deps.join(", ")));
    }
    line
}

pub fn print_tasks(tasks: &[Task]) {
    if tasks.is_empty() {
        println!("no tasks");
    }
    for t in tasks {
        println!("{}", task_line(t));
    }
}

pub fn print_task(t: &Task) {
    println!("{}", task_line(t));
    println!(
        "  filed by {}, updated {}",
        t.filed_by,
        ago(now(), t.updated_at)
    );
    if let Some(b) = &t.branch {
        println!("  branch {b}");
    }
    if let Some(p) = t.parent_id {
        println!("  parent #{p}");
    }
    if let Some(d) = t.discovered_from {
        println!("  discovered from #{d}");
    }
    if !t.body.is_empty() {
        println!("\n{}", t.body);
    }
}

pub fn print_inbox(mail: &[InboxEntry]) {
    if mail.is_empty() {
        println!("inbox empty");
        return;
    }
    let now = now();
    for m in mail {
        let flag = match (m.read, m.ack_required) {
            (false, _) => "new",
            (true, true) => "ack?",
            (true, false) => "",
        };
        println!(
            "#{:<5} {:<5} {:<12} [{}] {}  ({})",
            m.id,
            flag,
            m.from,
            m.kind,
            m.subject,
            ago(now, m.created_at)
        );
        if !m.preview.is_empty() {
            println!("       {}", m.preview);
        }
    }
    if mail.iter().any(|m| m.preview.ends_with('…')) {
        println!("\nswitchboard mail read <id> shows a message in full");
    }
    if mail.iter().any(|m| m.ack_required) {
        println!("ack-required mail stays here until: switchboard mail ack <id>");
    }
}

pub fn print_message(m: &Message) {
    println!("#{} [{}] {}", m.id, m.kind, m.subject);
    println!(
        "from {} to {}, {}",
        m.from_agent,
        m.to_agent,
        ago(now(), m.created_at)
    );
    if m.thread_id != m.id {
        println!("in thread #{}", m.thread_id);
    }
    if !m.refs.is_null() {
        println!("refs {}", m.refs);
    }
    if m.ack_required {
        println!("ack required: switchboard mail ack {}", m.id);
    }
    if !m.body.is_empty() {
        println!("\n{}", m.body);
    }
}

pub fn print_sent(m: &Message) {
    println!("sent #{} to {}", m.id, m.to_agent);
}

pub fn print_leases(leases: &[Lease]) {
    if leases.is_empty() {
        println!("no locks held");
    }
    for l in leases {
        println!(
            "{:<32} {:<12} {:<9} until {}",
            l.resource,
            l.holder,
            if l.exclusive { "exclusive" } else { "shared" },
            utc_hhmm(l.expires_at)
        );
    }
}

/// The machine's memory as the daemon reports it, e.g. "3.4 GB available
/// of 16 GB".
fn memory_line(m: &serde_json::Value) -> Option<String> {
    let gb = |mb: u64| format!("{:.1} GB", mb as f64 / 1024.0);
    let (total, available) = (m["total_mb"].as_u64()?, m["available_mb"].as_u64()?);
    let mut line = format!("{} available of {}", gb(available), gb(total));
    if m["critical"].as_bool() == Some(true) {
        line.push_str("; critical pressure, no new agents start");
    }
    Some(line)
}

/// `usage` gives what an agent has used, when it has run; `window` is the
/// plan's usage window, when known.
pub fn print_status(
    s: &Status,
    usage: impl Fn(&str) -> Option<crate::activity::Usage>,
    window: Option<String>,
    memory: &serde_json::Value,
) {
    if let Some(w) = window {
        println!("plan usage  {w}");
    }
    if let Some(line) = memory_line(&memory["machine"]) {
        println!("memory      {line}");
    }
    println!();
    println!("agents");
    if s.agents.is_empty() {
        println!("  none");
    }
    for a in &s.agents {
        let mem = memory["agents"][&a.name]["mb"]
            .as_u64()
            .map_or(String::new(), |mb| format!("{mb} MB"));
        println!(
            "  {:<12} {:<7} {:<24} {:>16} {:>8}  seen {}",
            a.name,
            a.state(),
            a.branch.as_deref().unwrap_or("-"),
            usage(&a.name).map_or(String::new(), |u| crate::activity::usage_cell(&u)),
            mem,
            ago(s.now, a.last_seen_at)
        );
        if let Some(t) = a.paused_until {
            println!(
                "  {:<12} usage limit reached; resumes {}",
                "",
                switchboard_core::utc_hhmm(t)
            );
        }
    }
    println!("\ntasks");
    if s.tasks.is_empty() {
        println!("  none open");
    }
    for t in &s.tasks {
        println!("  {}", task_line(t));
    }
    println!("\nlocks");
    if s.leases.is_empty() {
        println!("  none");
    }
    for l in &s.leases {
        println!(
            "  {:<32} {:<12} until {}",
            l.resource,
            l.holder,
            utc_hhmm(l.expires_at)
        );
    }
    println!("\nhuman inbox: {} unread or awaiting ack", s.human_unread);
    println!("\nrecent events");
    for e in s.events.iter().rev() {
        println!(
            "  {:<8} {:<12} {:<18} {}",
            ago(s.now, e.created_at),
            e.actor,
            e.kind,
            e.data
        );
    }
}
