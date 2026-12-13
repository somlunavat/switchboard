//! Agents' processes, so the daemon can stop what an agent left running
//! after its session ended: a dev server, a watcher, a test runner it
//! backgrounded, even one that detached into its own session or was
//! reparented to init.
//!
//! A process is an agent's if it carries the environment every agent
//! process inherits (`SWITCHBOARD_HOME`, `SWITCHBOARD_AGENT`,
//! `SWITCHBOARD_WORKTREE`), is in a live session's process group, or
//! descends from a process already known to be the agent's. The last two
//! matter on macOS, where `ps` cannot read the environment of Apple's own
//! binaries (`sh`, `sleep`, `/usr/bin/python3`). What is known stays known
//! after reparenting, identified by pid and start time so a reused pid is
//! never taken for it. A process that clears its environment and was never
//! seen while its parent lived is not found.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

/// One row of the process table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    /// Resident memory as `ps` reports it, in KB.
    pub rss_kb: u64,
    /// When it started, as `ps` prints it: with the pid, its identity.
    pub started: String,
    /// (agent, worktree) from its environment, if it is this daemon's.
    pub tag: Option<(String, String)>,
    /// The start of its command line, for the log.
    pub command: String,
}

/// The process table, tagged for the daemon at `home`. Empty if `ps`
/// cannot run.
pub fn table(home: &Path) -> Vec<Row> {
    // BSD `e` (no dash) appends each process's environment to its command.
    let Ok(out) = Command::new("ps")
        .args(["axeww", "-o", "pid=,ppid=,pgid=,rss=,lstart=,command="])
        .output()
    else {
        return Vec::new();
    };
    parse(
        &String::from_utf8_lossy(&out.stdout),
        &home.display().to_string(),
    )
}

fn parse(ps: &str, home: &str) -> Vec<Row> {
    let home_tag = format!("SWITCHBOARD_HOME={home}");
    ps.lines()
        .filter_map(|line| {
            let mut rest = line;
            let mut field = || {
                let (f, r) = rest.trim_start().split_once(' ')?;
                rest = r;
                Some(f)
            };
            let pid = field()?.parse().ok()?;
            let ppid = field()?.parse().ok()?;
            let pgid = field()?.parse().ok()?;
            let rss_kb = field()?.parse().ok()?;
            // lstart: "Sun Dec 13 14:02:11 2026".
            let started = (0..5)
                .map(|_| field())
                .collect::<Option<Vec<_>>>()?
                .join(" ");
            let command = rest.trim_start();
            let words: Vec<&str> = command.split(' ').collect();
            let value = |key: &str| {
                words
                    .iter()
                    .find_map(|w| w.strip_prefix(key))
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
            };
            let tag = words
                .contains(&home_tag.as_str())
                .then(|| {
                    Some((
                        value("SWITCHBOARD_AGENT=")?,
                        value("SWITCHBOARD_WORKTREE=")?,
                    ))
                })
                .flatten();
            Some(Row {
                pid,
                ppid,
                pgid,
                rss_kb,
                started,
                tag,
                command: command.chars().take(80).collect(),
            })
        })
        .collect()
}

/// Processes known to belong to agents, kept across passes.
#[derive(Default)]
pub struct Owned {
    /// (pid, started) -> agent.
    known: HashMap<(i32, String), String>,
}

impl Owned {
    /// Update from a fresh `table`, given each live session as (agent,
    /// process group), and return every known process still running with
    /// its agent. Processes that ended are forgotten.
    pub fn update<'a>(
        &mut self,
        table: &'a [Row],
        sessions: &[(String, i32)],
    ) -> Vec<(&'a Row, String)> {
        let id = |r: &Row| (r.pid, r.started.clone());
        self.known.retain(|k, _| table.iter().any(|r| id(r) == *k));
        // Parents usually come before children, but not always: repeat
        // until nothing new is found.
        loop {
            let by_pid: HashMap<i32, String> = table
                .iter()
                .filter_map(|r| Some((r.pid, self.known.get(&id(r))?.clone())))
                .collect();
            let mut found = false;
            for r in table {
                if self.known.contains_key(&id(r)) {
                    continue;
                }
                let agent = r
                    .tag
                    .as_ref()
                    .map(|(a, _)| a.clone())
                    .or_else(|| {
                        sessions
                            .iter()
                            .find(|(_, g)| *g == r.pgid)
                            .map(|(a, _)| a.clone())
                    })
                    .or_else(|| by_pid.get(&r.ppid).cloned());
                if let Some(agent) = agent {
                    self.known.insert(id(r), agent);
                    found = true;
                }
            }
            if !found {
                break;
            }
        }
        table
            .iter()
            .filter_map(|r| Some((r, self.known.get(&id(r))?.clone())))
            .collect()
    }
}

/// This process's id and process group.
pub fn me() -> (i32, i32) {
    unsafe extern "C" {
        fn getpgrp() -> i32;
    }
    // SAFETY: getpgrp has no preconditions and cannot fail.
    (std::process::id() as i32, unsafe { getpgrp() })
}

pub fn signal(pid: i32, force: bool) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGTERM: i32 = 15;
    const SIGKILL: i32 = 9;
    if pid > 1 {
        // SAFETY: a plain syscall; a gone process only makes it fail.
        unsafe { kill(pid, if force { SIGKILL } else { SIGTERM }) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "Sun Dec 13 14:02:11 2026";

    fn ps(rows: &[(i32, i32, i32, &str)]) -> String {
        rows.iter()
            .map(|(pid, ppid, pgid, cmd)| {
                format!("{pid:>5} {ppid:>5} {pgid:>5} {:>6} {T} {cmd}\n", 1000)
            })
            .collect()
    }

    #[test]
    fn tags_only_this_homes_agent_processes() {
        let rows = parse(
            &ps(&[
                (
                    101,
                    1,
                    101,
                    "claude -p SWITCHBOARD_AGENT=agent-1 SWITCHBOARD_HOME=/h SWITCHBOARD_WORKTREE=/w/a1",
                ),
                (
                    103,
                    1,
                    103,
                    "node s.js SWITCHBOARD_HOME=/other SWITCHBOARD_AGENT=agent-1 SWITCHBOARD_WORKTREE=/w/a1",
                ),
                (
                    104,
                    1,
                    104,
                    "sleep 5 SWITCHBOARD_HOME=/h/sub SWITCHBOARD_AGENT=agent-2 SWITCHBOARD_WORKTREE=/w/a2",
                ),
                (
                    105,
                    1,
                    105,
                    "claude SWITCHBOARD_HOME=/h SWITCHBOARD_AGENT=lead",
                ),
                (106, 1, 106, "vim notes"),
            ]),
            "/h",
        );
        assert_eq!(rows.len(), 5);
        assert_eq!((rows[0].rss_kb, rows[0].started.as_str()), (1000, T));
        assert_eq!(rows[0].tag, Some(("agent-1".into(), "/w/a1".into())));
        assert!(rows[1..].iter().all(|r| r.tag.is_none()));
    }

    #[test]
    fn untagged_children_and_group_members_stay_known_after_reparenting() {
        let tag = "SWITCHBOARD_AGENT=agent-1 SWITCHBOARD_HOME=/h SWITCHBOARD_WORKTREE=/w";
        let mut owned = Owned::default();
        let session = [("agent-1".to_owned(), 100)];
        let first = parse(
            &ps(&[
                (100, 1, 100, &format!("claude {tag}")),
                (200, 100, 100, "sh -c x"), // untagged, in the session's group
                (300, 1, 300, &format!("node {tag}")), // detached, tagged
                (301, 300, 300, "sh"),      // child of a tagged process
                (400, 1, 400, "vim"),
            ]),
            "/h",
        );
        let known: Vec<i32> = owned
            .update(&first, &session)
            .iter()
            .map(|(r, _)| r.pid)
            .collect();
        assert_eq!(known, [100, 200, 300, 301]);
        // The session ends; its shell is reparented and a pid is reused.
        let later = format!(
            "{:>5} {:>5} {:>5} Sun Dec 13 15:00:00 2026 vim\n",
            300, 1, 300
        );
        let second = parse(
            &(ps(&[(200, 1, 100, "sh -c x"), (301, 1, 300, "sh")]) + &later),
            "/h",
        );
        let known: Vec<i32> = owned
            .update(&second, &[])
            .iter()
            .map(|(r, _)| r.pid)
            .collect();
        assert_eq!(known, [200, 301]);
    }
}
