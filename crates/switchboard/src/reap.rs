//! `switchboard clean` (formerly `reap`): clean up after finished agents.
//!
//! An agent is reaped when nothing of its work would be lost: its branch is
//! merged into the base (by ancestry, or as a merged pull request for squash
//! merges) and its worktree has no uncommitted changes. `--force` reaps
//! anyway but still keeps an unmerged branch, so commits are never deleted.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use switchboard_core::HUMAN;
use switchboard_core::model::{Agent, AgentStatus, Status, TaskStatus};

use crate::client::Client;
use crate::harness;
use crate::paths;

pub struct Options {
    /// Only these agents (default: every done or failed agent).
    pub agents: Vec<String>,
    /// Branch the work must be merged into (default: the main worktree's).
    pub base: Option<String>,
    pub force: bool,
    pub dry_run: bool,
}

/// Untracked directories that tests and builds leave behind. They do not
/// count as unsaved work.
const CACHES: &[&str] = &[
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "node_modules",
    "target",
];

#[derive(Debug, PartialEq, Eq)]
enum Merged {
    Yes(&'static str),
    No,
}

pub fn run(home: &Path, o: Options) -> Result<()> {
    let mut client = Client::connect(home, HUMAN)?;
    let status: Status = client.get("status", Value::Null)?;
    let base = match &o.base {
        Some(b) => b.clone(),
        None => match crate::config::Config::current()?.base {
            Some(b) => b,
            None => main_branch()?,
        },
    };

    let mut agents: Vec<&Agent> = Vec::new();
    for name in &o.agents {
        match status.agents.iter().find(|a| &a.name == name) {
            Some(a) => agents.push(a),
            None => println!("{name}: not found (or already cleaned up)"),
        }
    }
    if o.agents.is_empty() {
        agents = status.agents.iter().collect();
        if agents.is_empty() {
            println!("no agents");
            return Ok(());
        }
    }

    for a in agents {
        if let Some(why) = busy(&status, a) {
            println!("kept   {}: {why}", a.name);
            continue;
        }
        let branch = a.branch.as_deref().filter(|b| branch_exists(b));
        let merged = branch.map_or(Merged::Yes("no branch"), |b| merged(b, &base));
        let worktree = a
            .worktree_path
            .as_deref()
            .map(Path::new)
            .filter(|w| w.exists());
        let dirty = worktree.map(uncommitted).transpose()?.unwrap_or_default();

        let mut reasons = Vec::new();
        if merged == Merged::No {
            reasons.push(format!(
                "{} is not merged into {base}",
                branch.unwrap_or("-")
            ));
        }
        if !dirty.is_empty() {
            reasons.push(format!("uncommitted changes in {}", dirty.join(", ")));
        }
        if !reasons.is_empty() && !o.force {
            println!(
                "kept   {}: {} (--force cleans it up anyway)",
                a.name,
                reasons.join("; ")
            );
            continue;
        }

        let mut done = Vec::new();
        if let Some(wt) = worktree {
            done.push("worktree removed");
            if !o.dry_run {
                remove_worktree(wt)?;
            }
        }
        match (branch, &merged) {
            (Some(b), Merged::Yes(_)) => {
                done.push("branch deleted");
                if !o.dry_run {
                    paths::git(None, &["branch", "-D", b])?;
                }
            }
            (Some(_), Merged::No) => done.push("unmerged branch kept"),
            (None, _) => {}
        }
        if !o.dry_run {
            archive(home, &a.name)?;
            client.call("agent_reap", json!({ "name": a.name }))?;
        }
        let why = match merged {
            Merged::Yes(how) => how.to_owned(),
            Merged::No => "forced".to_owned(),
        };
        println!(
            "{} {} ({why}): {}",
            if o.dry_run {
                "would clean up"
            } else {
                "cleaned up"
            },
            a.name,
            if done.is_empty() {
                "nothing on disk".into()
            } else {
                done.join(", ")
            }
        );
    }
    let _ = paths::git(None, &["worktree", "prune"]);
    Ok(())
}

/// Why an agent is not finished, if it is not. Finished agents usually sit
/// idle waiting for mail; one still holding a claimed task is mid-work.
fn busy(status: &Status, a: &Agent) -> Option<String> {
    if a.status == AgentStatus::Active {
        return Some("still active".into());
    }
    let held: Vec<String> = status
        .tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Claimed && t.assignee.as_deref() == Some(&a.name))
        .map(|t| format!("#{}", t.id))
        .collect();
    (!held.is_empty()).then(|| format!("{} and still holds {}", a.status, held.join(", ")))
}

/// The branch checked out in the repository's main worktree.
fn main_branch() -> Result<String> {
    paths::git(
        Some(&paths::main_checkout()?),
        &["rev-parse", "--abbrev-ref", "HEAD"],
    )
    .context("could not tell the base branch; pass --base")
}

fn branch_exists(branch: &str) -> bool {
    paths::git(
        None,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok()
}

fn merged(branch: &str, base: &str) -> Merged {
    if paths::git(None, &["merge-base", "--is-ancestor", branch, base]).is_ok() {
        return Merged::Yes("merged");
    }
    // Squash and rebase merges leave no ancestry; ask GitHub instead.
    let pr_merged = Command::new("gh")
        .args([
            "pr", "list", "--head", branch, "--state", "merged", "--json", "number", "--jq",
            "length",
        ])
        .output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() != "0");
    if pr_merged {
        Merged::Yes("pull request merged")
    } else {
        Merged::No
    }
}

/// Paths with uncommitted work, ignoring untracked build and test caches.
fn uncommitted(worktree: &Path) -> Result<Vec<String>> {
    let out = paths::git(Some(worktree), &["status", "--porcelain"])?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let path = l.get(3..)?.trim_end_matches('/');
            let cache = l.starts_with("??") && path.split('/').any(|part| CACHES.contains(&part));
            (!cache).then(|| path.to_owned())
        })
        .collect())
}

fn remove_worktree(wt: &Path) -> Result<()> {
    let wt = wt.to_str().context("worktree path is not UTF-8")?;
    // --force: what is left is caches, or the human passed --force.
    paths::git(None, &["worktree", "remove", "--force", wt])?;
    Ok(())
}

/// Keep the log under logs/archive and drop the saved harness arguments.
fn archive(home: &Path, agent: &str) -> Result<()> {
    let log = harness::log_path(home, agent);
    if log.exists() {
        let dir = log.parent().context("log has no parent")?.join("archive");
        fs::create_dir_all(&dir)?;
        fs::rename(&log, dir.join(log.file_name().context("log has no name")?))?;
    }
    harness::forget(home, agent);
    Ok(())
}
