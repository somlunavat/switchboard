//! `switchboard plan "goal"`: Claude reads the repository and splits the
//! goal into tasks with dependencies. Once the human approves, the tasks
//! are filed and queued, and the daemon starts agents on them as they
//! become ready, up to `max_agents` at a time.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, IsTerminal, Write};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use switchboard_core::model::Task;

use crate::client::Client;
use crate::config::Config;
use crate::paths;

const MAX_TASKS: usize = 12;

const SCHEMA: &str = r#"{"type":"object","properties":{"tasks":{"type":"array","items":{"type":"object","properties":{"key":{"type":"string","description":"short unique slug"},"title":{"type":"string","description":"imperative, under 70 characters"},"body":{"type":"string","description":"what to change, where, and how to know it is done"},"depends_on":{"type":"array","items":{"type":"string"},"description":"keys of tasks that must land first"}},"required":["key","title","body","depends_on"]}}},"required":["tasks"]}"#;

#[derive(Debug, Deserialize, PartialEq)]
pub struct Planned {
    pub key: String,
    pub title: String,
    pub body: String,
    pub depends_on: Vec<String>,
}

pub struct Options {
    pub goal: String,
    /// Queue the plan without asking.
    pub yes: bool,
    /// Extra arguments for claude, e.g. `--model`.
    pub args: Vec<String>,
}

pub fn run(client: &mut Client, o: &Options) -> Result<()> {
    let repo = paths::main_checkout()?;
    let config = Config::load(&repo)?;
    eprintln!("planning with Claude Code (reads the repository, changes nothing)…");
    let args = crate::harness::with_model(&o.args, config.plan_model.as_deref());
    let bin = std::env::var("SWITCHBOARD_CLAUDE_BIN").unwrap_or_else(|_| "claude".into());
    let out = Command::new(&bin)
        .current_dir(&repo)
        .args(["-p", &prompt(&o.goal, config.max_agents())])
        .args(["--output-format", "json", "--json-schema", SCHEMA])
        .args([
            "--tools",
            "Read,Glob,Grep",
            "--allowedTools",
            "Read,Glob,Grep",
        ])
        .args(crate::harness::isolation_flags(&args))
        .args(&args)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("could not run `{bin}`"))?;
    let reply: Value = serde_json::from_slice(&out.stdout).with_context(|| {
        format!(
            "{bin} did not answer with JSON: {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })?;
    ensure!(
        reply["is_error"] != true && reply["structured_output"].is_object(),
        "planning failed: {}",
        reply["result"].as_str().unwrap_or("no plan returned")
    );
    let tasks: Vec<Planned> = serde_json::from_value(reply["structured_output"]["tasks"].clone())?;
    let order = validate(&tasks)?;
    print_plan(&tasks, &order, &reply);

    if !o.yes {
        if !std::io::stdin().is_terminal() {
            println!("\nnot queued: rerun with --yes to queue it");
            return Ok(());
        }
        print!("\nqueue these {} tasks? [y/N] ", tasks.len());
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("not queued");
            return Ok(());
        }
    }
    let mut ids: HashMap<&str, i64> = HashMap::new();
    for &i in &order {
        let t = &tasks[i];
        let deps: Vec<i64> = t.depends_on.iter().map(|k| ids[k.as_str()]).collect();
        let filed: Task = client.get(
            "file_task",
            json!({ "title": t.title, "body": t.body, "depends_on": deps }),
        )?;
        ids.insert(&t.key, filed.id);
    }
    let all: Vec<i64> = order.iter().map(|&i| ids[tasks[i].key.as_str()]).collect();
    client.call("task_queue", json!({ "ids": all }))?;
    println!(
        "\nqueued #{}–#{}: agents start on ready tasks now, up to {} at a time (max_agents).\nWatch them with `switchboard`; land their work with `switchboard land`.",
        all.iter().min().unwrap_or(&0),
        all.iter().max().unwrap_or(&0),
        config.max_agents()
    );
    Ok(())
}

fn prompt(goal: &str, agents: usize) -> String {
    format!(
        "You are planning work for up to {agents} coding agents that will work in parallel, \
         each in its own git worktree of this repository. Read the code as much as you need, \
         then split this goal into tasks:\n\n{goal}\n\n\
         Each task must be something one agent can finish and test on its own, touching \
         files the other tasks do not, so the agents do not collide. Make the body \
         self-contained: the agent sees only its own task. Name the files to read and to \
         change, and the exact names, signatures and behaviour to implement, but do not \
         restate code the agent can read, and do not ask it to re-read files to confirm. \
         Use depends_on only when a task \
         truly needs another's code to exist first; prefer tasks that can run at the same \
         time. Use at most {MAX_TASKS} tasks; fewer is better when the goal is small."
    )
}

/// Check keys are unique and dependencies exist and form no cycle.
/// Returns task indexes in an order where dependencies come first.
pub fn validate(tasks: &[Planned]) -> Result<Vec<usize>> {
    ensure!(!tasks.is_empty(), "the plan has no tasks");
    ensure!(
        tasks.len() <= MAX_TASKS,
        "the plan has {} tasks; at most {MAX_TASKS}",
        tasks.len()
    );
    let mut index = HashMap::new();
    for (i, t) in tasks.iter().enumerate() {
        ensure!(!t.title.trim().is_empty(), "task `{}` has no title", t.key);
        if index.insert(t.key.as_str(), i).is_some() {
            bail!("two tasks share the key `{}`", t.key);
        }
    }
    for t in tasks {
        for d in &t.depends_on {
            ensure!(
                index.contains_key(d.as_str()),
                "task `{}` depends on unknown `{d}`",
                t.key
            );
        }
    }
    let mut done = HashSet::new();
    let mut order = Vec::with_capacity(tasks.len());
    while order.len() < tasks.len() {
        let next = (0..tasks.len()).find(|&i| {
            !done.contains(&i)
                && tasks[i]
                    .depends_on
                    .iter()
                    .all(|d| done.contains(&index[d.as_str()]))
        });
        let Some(i) = next else {
            bail!("the plan's dependencies form a cycle");
        };
        done.insert(i);
        order.push(i);
    }
    Ok(order)
}

fn print_plan(tasks: &[Planned], order: &[usize], reply: &Value) {
    let n: HashMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(n, &i)| (tasks[i].key.as_str(), n + 1))
        .collect();
    println!();
    for (n_, &i) in order.iter().enumerate() {
        let t = &tasks[i];
        let after = if t.depends_on.is_empty() {
            String::new()
        } else {
            let deps: Vec<String> = t
                .depends_on
                .iter()
                .map(|d| n[d.as_str()].to_string())
                .collect();
            format!("  (after {})", deps.join(", "))
        };
        println!("{:>2}. {}{after}", n_ + 1, t.title);
        for line in t.body.lines() {
            println!("      {line}");
        }
    }
    let (usd, tokens) = crate::activity::result_usage(reply);
    if tokens.total() > 0 {
        println!(
            "\nplanning used {} tokens (~${usd:.2} at API prices)",
            crate::activity::short_count(tokens.total())
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(key: &str, deps: &[&str]) -> Planned {
        Planned {
            key: key.into(),
            title: format!("do {key}"),
            body: String::new(),
            depends_on: deps.iter().map(|d| (*d).to_owned()).collect(),
        }
    }

    #[test]
    fn orders_dependencies_first_and_rejects_bad_plans() {
        let plan = [
            t("api", &["model"]),
            t("model", &[]),
            t("ui", &["api", "model"]),
        ];
        assert_eq!(validate(&plan).unwrap(), [1, 0, 2]);
        assert!(
            validate(&[t("a", &["b"]), t("b", &["a"])])
                .unwrap_err()
                .to_string()
                .contains("cycle")
        );
        assert!(
            validate(&[t("a", &["x"])])
                .unwrap_err()
                .to_string()
                .contains("unknown `x`")
        );
        assert!(
            validate(&[t("a", &[]), t("a", &[])])
                .unwrap_err()
                .to_string()
                .contains("share")
        );
        assert!(validate(&[]).is_err());
    }
}
