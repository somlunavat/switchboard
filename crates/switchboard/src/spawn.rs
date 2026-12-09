//! `switchboard spawn`: worktree + branch + registration + task + harness.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;
use switchboard_core::HUMAN;
use switchboard_core::model::{Agent, Task};

use crate::client::Client;
use crate::harness::{self, Launch};
use crate::paths;

pub struct Options {
    pub task: String,
    pub name: Option<String>,
    pub base: String,
    pub harness: String,
    pub interactive: bool,
    pub args: Vec<String>,
}

#[derive(Deserialize)]
struct Prepared {
    agent: Agent,
    task: Task,
}

pub fn run(home: &Path, o: Options) -> Result<()> {
    let harness = harness::get(&o.harness)?;
    let mut client = Client::connect(home, HUMAN)?;

    let task_id = match o.task.trim().parse::<i64>() {
        Ok(id) => id,
        Err(_) => {
            client
                .get::<Task>("file_task", json!({ "title": o.task }))?
                .id
        }
    };
    let root = paths::worktree_root()?;
    let Prepared { agent, task } = client.get(
        "spawn_prepare",
        json!({
            "name": o.name,
            "harness": harness.name(),
            "task_id": task_id,
            "worktree_root": root.display().to_string(),
        }),
    )?;

    let started = start(home, &mut client, &*harness, &agent, &task, &o);
    if let Err(e) = started {
        // Give the task back; the agent never ran.
        let _ = client.call("spawn_abort", json!({ "name": agent.name }));
        return Err(e);
    }
    Ok(())
}

fn start(
    home: &Path,
    client: &mut Client,
    harness: &dyn harness::Harness,
    agent: &Agent,
    task: &Task,
    o: &Options,
) -> Result<()> {
    let wt = agent
        .worktree_path
        .as_deref()
        .context("agent has no worktree")?;
    let branch = agent.branch.as_deref().context("agent has no branch")?;
    paths::git(None, &["worktree", "add", "-b", branch, wt, &o.base])
        .with_context(|| format!("could not create worktree {wt}"))?;
    harness.install_hooks(Path::new(wt))?;
    harness::save_args(home, &agent.name, &o.args)?;

    let prompt = prompt(agent, task, branch);
    let launch = Launch {
        home,
        agent,
        prompt: &prompt,
        args: &o.args,
        interactive: o.interactive,
    };
    if !o.interactive {
        println!(
            "spawned {} on task #{} \"{}\"\n  branch:   {branch}\n  worktree: {wt}\n  log:      {}",
            agent.name,
            task.id,
            task.title,
            harness::log_path(home, &agent.name).display()
        );
    }
    // The watchdog fails agents whose process dies. An interactive launch
    // execs in place, so this process's pid becomes the harness's.
    let record = |client: &mut Client, pid: u32| {
        client.call("agent_pid", json!({ "name": agent.name, "pid": pid }))
    };
    if o.interactive {
        record(client, std::process::id())?;
    }
    if let Some(child) = harness.launch(&launch)? {
        record(client, child.id())?;
    }
    Ok(())
}

fn prompt(agent: &Agent, task: &Task, branch: &str) -> String {
    let mut p = format!(
        "You are {}, one of several coding agents working in parallel. \
         Your task is #{}: {}\n",
        agent.name, task.id, task.title
    );
    if !task.body.is_empty() {
        p.push_str(&format!("\n{}\n", task.body));
    }
    p.push_str(&format!(
        "\nYou work in your own git worktree on branch `{branch}`. Coordinate through the \
         switchboard MCP tools: lease paths before editing shared areas, message other agents \
         or `human` when you need something, and file_task for work you discover. When you \
         finish, push your branch, open a pull request (never merge it), then call `done` \
         with a short summary and the PR link in refs."
    ));
    p
}
