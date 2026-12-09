//! `switchboard land`: bring finished agents' work onto the base branch, in
//! dependency order. For each agent: rebase its branch onto the base in its
//! own worktree, run the project's test command there, then land it.
//!
//! Without a git remote, landing fast-forwards the base branch locally. With
//! one, the rebased branch is pushed so its pull request is up to date, and
//! merged with `gh` only when `--merge` is given. A conflict or failing test
//! goes back to the agent as mail, which resumes it to fix.

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use switchboard_core::model::{Agent, AgentStatus, Kind, Task};

use crate::client::Client;
use crate::config::Config;
use crate::paths;
use crate::spawn::Publish;

pub struct Options {
    pub agents: Vec<String>,
    /// Merge pull requests with gh after preparing them.
    pub merge: bool,
    pub dry_run: bool,
}

/// One agent's work to land.
struct Candidate {
    agent: Agent,
    task: Option<Task>,
}

enum Outcome {
    Landed(String),
    /// Sent back to the agent: why.
    Returned(String),
    Skipped(String),
}

pub fn run(client: &mut Client, o: &Options) -> Result<()> {
    let config = Config::current()?;
    let base = config.base_branch()?;
    let publish = Publish::detect();
    if o.merge && publish != Publish::PullRequest {
        bail!("--merge needs a git remote and gh logged in; without them, land merges locally");
    }
    let agents: Vec<Agent> = client
        .get::<switchboard_core::model::Status>("status", Value::Null)?
        .agents;
    let tasks: Vec<Task> = client.get("task_list", json!({ "all": true }))?;
    let wanted: HashSet<&str> = o.agents.iter().map(String::as_str).collect();
    for name in &wanted {
        if !agents.iter().any(|a| a.name == *name) {
            bail!("no agent named `{name}`");
        }
    }
    let mut candidates = Vec::new();
    for agent in agents {
        if !wanted.is_empty() && !wanted.contains(agent.name.as_str()) {
            continue;
        }
        if let Some(why) = not_ready(&agent, &base) {
            if !wanted.is_empty() {
                println!("skipped {}: {why}", agent.name);
            }
            continue;
        }
        // The agent's most recent task says what the work is and what it
        // depends on.
        let task = tasks
            .iter()
            .filter(|t| t.assignee.as_deref() == Some(&agent.name))
            .max_by_key(|t| t.id)
            .cloned();
        candidates.push(Candidate { agent, task });
    }
    if candidates.is_empty() {
        println!("nothing to land: no finished agent has commits beyond {base}");
        return Ok(());
    }
    let remote = publish != Publish::Local;
    if remote && !o.dry_run {
        paths::git(None, &["fetch", "--quiet", "origin", &base])
            .with_context(|| format!("could not fetch {base} from origin"))?;
    }
    let onto = if remote {
        format!("origin/{base}")
    } else {
        base.clone()
    };
    for c in order(candidates) {
        let label = match &c.task {
            Some(t) => format!("{} (#{} {})", c.agent.name, t.id, t.title),
            None => c.agent.name.clone(),
        };
        if o.dry_run {
            println!(
                "would land {label}: rebase onto {onto}, test, {}",
                verb(publish, o.merge)
            );
            continue;
        }
        match land_one(&c.agent, &onto, &base, &config, publish, o.merge) {
            Ok(Outcome::Landed(how)) => println!("landed   {label}: {how}"),
            Ok(Outcome::Skipped(why)) => println!("skipped  {label}: {why}"),
            Ok(Outcome::Returned(why)) => {
                let (subject, body) = why.split_once('\n').unwrap_or((&why, ""));
                client.call(
                    "send",
                    json!({ "to": c.agent.name, "subject": format!("land: {subject}"),
                            "body": format!("{subject}\n{body}\nFix it on your branch, commit, and call `done` again."),
                            "kind": Kind::Blocked.as_str() }),
                )?;
                println!("returned {label}: {subject}; told {}", c.agent.name);
            }
            Err(e) => println!("failed   {label}: {e:#}"),
        }
    }
    Ok(())
}

fn verb(publish: Publish, merge: bool) -> &'static str {
    match (publish, merge) {
        (Publish::Local, _) => "fast-forward the base branch",
        (_, true) => "push and merge the pull request",
        (_, false) => "push so the pull request is up to date",
    }
}

/// Why `agent` cannot land now, if it cannot.
fn not_ready(agent: &Agent, base: &str) -> Option<String> {
    match agent.status {
        AgentStatus::Active => return Some("still working".into()),
        AgentStatus::Failed => return Some("failed; look at it before landing".into()),
        _ => {}
    }
    let (Some(branch), Some(wt)) = (&agent.branch, &agent.worktree_path) else {
        return Some("no branch".into());
    };
    if !Path::new(wt).is_dir() {
        return Some("worktree is gone".into());
    }
    let ahead = paths::git(None, &["rev-list", "--count", &format!("{base}..{branch}")]).ok()?;
    if ahead == "0" {
        return Some(format!("nothing beyond {base}"));
    }
    let dirty = paths::git(
        Some(Path::new(wt)),
        &["status", "--porcelain", "--untracked-files=no"],
    )
    .ok()?;
    (!dirty.is_empty()).then(|| "uncommitted changes in its worktree".into())
}

/// Dependencies first; otherwise in task order, then agent order.
fn order(mut cs: Vec<Candidate>) -> Vec<Candidate> {
    cs.sort_by_key(|c| (c.task.as_ref().map_or(i64::MAX, |t| t.id), c.agent.id));
    let ids: HashSet<i64> = cs
        .iter()
        .filter_map(|c| c.task.as_ref().map(|t| t.id))
        .collect();
    let mut placed: HashSet<i64> = HashSet::new();
    let mut out = Vec::with_capacity(cs.len());
    while !cs.is_empty() {
        let ready = cs.iter().position(|c| {
            c.task.as_ref().is_none_or(|t| {
                t.depends_on
                    .iter()
                    .all(|d| !ids.contains(d) || placed.contains(d))
            })
        });
        // A dependency cycle: keep task order for the rest.
        let c = cs.remove(ready.unwrap_or(0));
        if let Some(t) = &c.task {
            placed.insert(t.id);
        }
        out.push(c);
    }
    out
}

fn land_one(
    agent: &Agent,
    onto: &str,
    base: &str,
    config: &Config,
    publish: Publish,
    merge: bool,
) -> Result<Outcome> {
    let wt = Path::new(agent.worktree_path.as_deref().context("no worktree")?);
    let branch = agent.branch.as_deref().context("no branch")?;
    let git = |args: &[&str]| paths::git(Some(wt), args);

    if let Err(e) = git(&["rebase", "--quiet", onto]) {
        let files = git(&["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
        let _ = git(&["rebase", "--abort"]);
        // Not a conflict (no identity, a hook, a locked index): the agent
        // cannot fix that, so report it here instead.
        if files.is_empty() {
            return Err(e.context(format!("could not rebase onto {onto}")));
        }
        let files = files
            .lines()
            .map(|f| format!("`{f}`"))
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(Outcome::Returned(format!(
            "rebasing onto {onto} conflicts\nConflicting files: {files}. Rebase your branch onto {onto} and resolve them."
        )));
    }
    if let Some(test) = &config.test {
        let out = Command::new("sh")
            .args(["-c", &format!("{test} 2>&1")])
            .current_dir(wt)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("could not run `{test}`"))?;
        if !out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            let tail: Vec<&str> = text.lines().rev().take(40).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            return Ok(Outcome::Returned(format!(
                "`{test}` fails after rebasing onto {onto}\n```\n{}\n```",
                tail.join("\n")
            )));
        }
    }
    let tested = if config.test.is_some() {
        "tests pass"
    } else {
        "no test command set"
    };
    match publish {
        Publish::Local => {
            fast_forward(base, branch)?;
            Ok(Outcome::Landed(format!(
                "rebased, {tested}, {base} fast-forwarded"
            )))
        }
        Publish::Push | Publish::PullRequest => {
            git(&["push", "--quiet", "--force-with-lease", "origin", branch])
                .context("could not push the rebased branch")?;
            if !merge {
                return Ok(Outcome::Landed(format!(
                    "rebased, {tested}, pushed; merge with --merge"
                )));
            }
            let ok = Command::new("gh")
                .args(["pr", "merge", branch, "--merge"])
                .current_dir(wt)
                .stdout(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                return Ok(Outcome::Skipped(
                    "pushed, but gh could not merge the pull request".into(),
                ));
            }
            // The next agent rebases onto what was just merged.
            paths::git(None, &["fetch", "--quiet", "origin", base])?;
            Ok(Outcome::Landed(format!(
                "rebased, {tested}, pull request merged"
            )))
        }
    }
}

/// Move `base` to `branch`, which must be a fast-forward. Updates the
/// checkout too when `base` is checked out in the main worktree, and
/// refuses if that checkout has uncommitted changes.
fn fast_forward(base: &str, branch: &str) -> Result<()> {
    let main = paths::main_checkout()?;
    let current = paths::git(Some(&main), &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if current == base {
        let dirty = paths::git(
            Some(&main),
            &["status", "--porcelain", "--untracked-files=no"],
        )?;
        if !dirty.is_empty() {
            bail!(
                "{base} is checked out in {} with uncommitted changes; commit or stash them",
                main.display()
            );
        }
        paths::git(Some(&main), &["merge", "--quiet", "--ff-only", branch])?;
    } else {
        paths::git(
            Some(&main),
            &["fetch", "--quiet", ".", &format!("{branch}:{base}")],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(agent: i64, task: Option<(i64, &[i64])>) -> Candidate {
        let agent: Agent = serde_json::from_value(json!({"id": agent, "created_at": 0,
            "name": format!("agent-{agent}"), "harness": "claude-code", "status": "idle",
            "last_seen_at": 0}))
        .unwrap();
        let task = task.map(|(id, deps)| {
            serde_json::from_value(json!({"id": id, "created_at": 0, "updated_at": 0,
                "title": "t", "status": "done", "filed_by": "human", "depends_on": deps}))
            .unwrap()
        });
        Candidate { agent, task }
    }

    #[test]
    fn lands_dependencies_first() {
        let names = |cs: Vec<Candidate>| {
            order(cs)
                .into_iter()
                .map(|c| c.agent.id)
                .collect::<Vec<_>>()
        };
        // agent-1's task #5 depends on agent-2's #7; #9 depends on a task
        // that is not landing now, so it does not wait.
        assert_eq!(
            names(vec![
                c(1, Some((5, &[7]))),
                c(2, Some((7, &[]))),
                c(3, Some((9, &[4])))
            ]),
            [2, 1, 3]
        );
        // A cycle still lands everything, in task order.
        assert_eq!(
            names(vec![c(1, Some((5, &[6]))), c(2, Some((6, &[5])))]),
            [1, 2]
        );
        assert_eq!(names(vec![c(4, None), c(3, Some((2, &[])))]), [3, 4]);
    }
}
