//! `switchboard spawn`: worktree + branch + registration + task + harness.

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::json;
use switchboard_core::HUMAN;
use switchboard_core::model::{Agent, Task, TaskStatus};

use crate::client::Client;
use crate::config::Config;
use crate::deps::{self, Shared};
use crate::harness::{self, Launch, Permissions, Saved};
use crate::paths;

pub struct Options {
    pub task: String,
    pub name: Option<String>,
    /// Commit or branch to start from (default: the config's base, else HEAD).
    pub base: Option<String>,
    pub harness: String,
    pub interactive: bool,
    /// Permission presets: auto, none, edit, git, gh, test.
    pub allow: Vec<String>,
    /// Install dependencies from scratch instead of cloning the main
    /// checkout's gitignored dependency directories.
    pub fresh_deps: bool,
    pub args: Vec<String>,
}

/// How an agent can deliver its work, decided from the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publish {
    /// A remote and an authenticated gh: push and open a pull request.
    PullRequest,
    /// A remote but no gh: push the branch; the human opens the PR.
    Push,
    /// No remote: commit on the branch and report the commit.
    Local,
}

impl Publish {
    pub fn detect() -> Self {
        let has_remote = paths::git(None, &["remote"]).is_ok_and(|r| !r.is_empty());
        if !has_remote {
            return Self::Local;
        }
        // `gh auth token` is a local check: no network round trip.
        let gh_ready = std::process::Command::new("gh")
            .args(["auth", "token"])
            .output()
            .is_ok_and(|o| o.status.success());
        if gh_ready {
            Self::PullRequest
        } else {
            Self::Push
        }
    }
}

/// Expand `--allow` presets for a worktree. `auto` means edit, git, the
/// project's test tools, and gh when pull requests are possible. The test
/// tools always include the program of the configured `test` command:
/// agents are told to run it, and headless they cannot ask to.
fn permissions(
    allow: &[String],
    worktree: &Path,
    publish: Publish,
    test: Option<&str>,
) -> Result<Permissions> {
    let mut tools: Vec<String> = test.and_then(program).into_iter().collect();
    for t in test_tools(worktree) {
        if !tools.iter().any(|x| x == t) {
            tools.push(t.to_owned());
        }
    }
    let mut p = Permissions::default();
    let mut add = |c: &str| {
        if !p.commands.iter().any(|x| x == c) {
            p.commands.push(c.to_owned());
        }
    };
    let mut edit = false;
    for preset in allow {
        match preset.as_str() {
            "none" => {}
            "edit" => edit = true,
            "git" => add("git"),
            "gh" => add("gh"),
            "test" => tools.iter().for_each(|c| add(c)),
            "auto" => {
                edit = true;
                add("git");
                tools.iter().for_each(|c| add(c));
                if publish == Publish::PullRequest {
                    add("gh");
                }
            }
            other => {
                bail!("unknown --allow preset `{other}`; use auto, none, edit, git, gh or test")
            }
        }
    }
    p.edit = edit;
    Ok(p)
}

/// The program a shell command runs: its first word after any `VAR=value`
/// assignments. None for commands too complex to name one program.
fn program(command: &str) -> Option<String> {
    let first = command
        .split_whitespace()
        .find(|w| !(w.contains('=') && !w.starts_with('=')))?;
    let shell_syntax = |c: char| "|&;<>()$`'\"\\*?[]{}".contains(c);
    (!first.chars().any(shell_syntax)).then(|| first.to_owned())
}

/// Build and test commands for the project in `dir`, from its manifests.
fn test_tools(dir: &Path) -> Vec<&'static str> {
    let has = |f: &str| dir.join(f).exists();
    let mut tools = Vec::new();
    if has("Cargo.toml") {
        tools.push("cargo");
    }
    if has("package.json") {
        tools.extend(["npm", "npx", "pnpm", "yarn", "node"]);
    }
    let python = ["pyproject.toml", "setup.py", "requirements.txt"]
        .iter()
        .any(|f| has(f))
        || std::fs::read_dir(dir).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|e| e.path().extension().is_some_and(|x| x == "py"))
        });
    if python {
        tools.extend(["python3", "python", "pytest", "uv"]);
    }
    if has("go.mod") {
        tools.push("go");
    }
    if has("Makefile") {
        tools.push("make");
    }
    tools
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
    let config = Config::current()?;
    let base = o
        .base
        .as_deref()
        .or(config.base.as_deref())
        .unwrap_or("HEAD");
    paths::git(None, &["worktree", "add", "-b", branch, wt, base])
        .with_context(|| format!("could not create worktree {wt}"))?;
    let inherited = inherit_dependencies(client, task, Path::new(wt));
    if let Err(e) = prepare(home, agent, Path::new(wt), &config) {
        // Leave nothing half-made behind: the task goes back via spawn_abort.
        let _ = paths::git(None, &["worktree", "remove", "--force", wt]);
        let _ = paths::git(None, &["branch", "-D", branch]);
        return Err(e);
    }
    harness.install_hooks(Path::new(wt))?;
    let shared = if o.fresh_deps {
        Vec::new()
    } else {
        deps::share(&paths::main_checkout()?, Path::new(wt))
    };
    let publish = Publish::detect();
    let saved = Saved {
        // Saved, so a resumed agent keeps its model.
        args: harness::with_model(&o.args, config.model.as_deref()),
        permissions: permissions(&o.allow, Path::new(wt), publish, config.test.as_deref())?,
    };
    harness::save(home, &agent.name, &saved)?;

    let mut prompt = prompt(agent, task, branch, publish, config.test.as_deref());
    prompt.push_str(&inherited.note());
    let launch = Launch {
        home,
        agent,
        prompt: &prompt,
        args: &saved.args,
        permissions: &saved.permissions,
        interactive: o.interactive,
    };
    if !o.interactive {
        println!(
            "spawned {} on task #{} \"{}\"\n  branch:   {branch}\n  worktree: {wt}\n  log:      {}\n  allowed:  {}\n  delivers: {}",
            agent.name,
            task.id,
            task.title,
            harness::log_path(home, &agent.name).display(),
            describe(&saved.permissions),
            match publish {
                Publish::PullRequest => "pull request",
                Publish::Push => "pushed branch (no gh, so you open the PR)",
                Publish::Local => "local commits (no git remote)",
            }
        );
        for (id, b) in &inherited.merged {
            println!("  includes: #{id}'s work ({b})");
        }
        for (id, b) in &inherited.conflicted {
            println!("  includes: not #{id}'s work: {b} does not merge cleanly; the agent is told");
        }
        for s in &shared {
            match s {
                Shared::Cloned(d) => println!("  deps:     {d} cloned from the main checkout"),
                Shared::Unsupported(d) => println!(
                    "  deps:     {d} not shared (this filesystem cannot clone); the agent installs its own"
                ),
            }
        }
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

/// The finished dependencies whose branches a new worktree starts with.
#[derive(Default)]
struct Inherited {
    merged: Vec<(i64, String)>,
    conflicted: Vec<(i64, String)>,
}

impl Inherited {
    /// What the agent is told about the work it starts with.
    fn note(&self) -> String {
        let list = |v: &[(i64, String)]| {
            v.iter()
                .map(|(id, b)| format!("#{id} (`{b}`)"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut p = String::new();
        if !self.merged.is_empty() {
            p.push_str(&format!(
                "\n\nYour branch already includes the finished work of {}, which this task \
                 depends on: build on it as it is in your worktree.",
                list(&self.merged)
            ));
        }
        if !self.conflicted.is_empty() {
            p.push_str(&format!(
                "\n\nThis task depends on {}, which could not be merged into your branch \
                 cleanly, so that work is not in your worktree. Read it with \
                 `git show <branch>:<path>`.",
                list(&self.conflicted)
            ));
        }
        p
    }
}

/// Merge the branches of `task`'s finished dependencies into the new
/// worktree, so an agent starts from the work it builds on rather than
/// from a base where that work has not landed yet. A branch that does not
/// merge cleanly is left out. `land` later rebases onto the base, where
/// the dependencies' commits have landed first.
fn inherit_dependencies(client: &mut Client, task: &Task, wt: &Path) -> Inherited {
    let mut out = Inherited::default();
    let git = |args: &[&str]| paths::git(Some(wt), args);
    for &id in &task.depends_on {
        let Ok(dep) = client.get::<Task>("task_show", json!({ "id": id })) else {
            continue;
        };
        let Some(b) = dep.branch.filter(|_| dep.status == TaskStatus::Done) else {
            continue;
        };
        // Gone (cleaned up after landing), or already in the base.
        if git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{b}"),
        ])
        .is_err()
            || git(&["merge-base", "--is-ancestor", &b, "HEAD"]).is_ok()
        {
            continue;
        }
        let msg = format!("Start from #{id}'s work ({b})");
        if git(&["merge", "--no-edit", "--quiet", "-m", &msg, &b]).is_ok() {
            out.merged.push((id, b));
        } else {
            let _ = git(&["merge", "--abort"]);
            out.conflicted.push((id, b));
        }
    }
    out
}

/// Run the config's setup command in a new worktree, output to the agent's
/// log, so the agent starts with dependencies in place.
fn prepare(home: &Path, agent: &Agent, wt: &Path, config: &Config) -> Result<()> {
    let Some(setup) = &config.setup else {
        return Ok(());
    };
    let log = harness::log_path(home, &agent.name);
    std::fs::create_dir_all(log.parent().context("log has no parent")?)?;
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)?;
    let started = std::time::Instant::now();
    let status = std::process::Command::new("sh")
        .args(["-c", setup])
        .current_dir(wt)
        .stdin(std::process::Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        .status()
        .with_context(|| format!("could not run setup `{setup}`"))?;
    if !status.success() {
        bail!("setup `{setup}` failed ({status}); see {}", log.display());
    }
    println!(
        "  setup:    {setup} ({:.1}s)",
        started.elapsed().as_secs_f32()
    );
    Ok(())
}

fn describe(p: &Permissions) -> String {
    let mut parts: Vec<String> = Vec::new();
    if p.edit {
        parts.push("edits".into());
    }
    parts.extend(p.commands.iter().cloned());
    if parts.is_empty() {
        "nothing beyond switchboard tools".into()
    } else {
        parts.join(", ")
    }
}

fn prompt(
    agent: &Agent,
    task: &Task,
    branch: &str,
    publish: Publish,
    test: Option<&str>,
) -> String {
    let mut p = format!(
        "You are {}, one of several coding agents working in parallel. \
         Your task is #{}: {}\n",
        agent.name, task.id, task.title
    );
    if !task.body.is_empty() {
        p.push_str(&format!("\n{}\n", task.body));
    }
    p.push_str(&format!(
        "\nYou work in your own git worktree on branch `{branch}`; files you edit are locked \
         for you. Use the switchboard tools only when you need someone (`send` to another \
         agent or `human`) or find other work (`file_task`). Read what you need in as few \
         calls as you can.\n\n"
    ));
    // One command to check and deliver, then `done`, which ends the session.
    let check = test.map_or(String::new(), |t| format!("`{t}` && "));
    let finish = match publish {
        Publish::PullRequest => format!(
            "When you finish, deliver in one Bash command: {check}`git add` your files, commit, \
             push and `gh pr create` (never merge). Then call `done` with a one-line summary \
             and the PR URL in refs."
        ),
        Publish::Push => format!(
            "When you finish, deliver in one Bash command: {check}`git add` your files, commit \
             and push your branch (`gh` is not available, so do not open a pull request; the \
             human will). Then call `done` with a one-line summary and the branch in refs."
        ),
        Publish::Local => format!(
            "This repository has no git remote: do not push or open a pull request. When you \
             finish, in one Bash command: {check}`git add` your files and commit. Then call \
             `done` with a one-line summary and the commit sha in refs."
        ),
    };
    p.push_str(&finish);
    if let Some(test) = test {
        p.push_str(&format!(
            " Work lands only when `{test}` passes, so run `{test}` and make sure it passes first."
        ));
    }
    p.push_str(" `done` ends your session: write nothing after it.");
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_with(files: &[&str]) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "sb-spawn-{}-{}",
            std::process::id(),
            files.join("-")
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for f in files {
            std::fs::write(d.join(f), "").unwrap();
        }
        d
    }

    #[test]
    fn auto_permissions_follow_the_repo() {
        let d = dir_with(&["Cargo.toml", "calc.py"]);
        let p = permissions(&["auto".into()], &d, Publish::PullRequest, None).unwrap();
        assert!(p.edit);
        assert_eq!(
            p.commands,
            ["git", "cargo", "python3", "python", "pytest", "uv", "gh"]
        );
        let local = permissions(&["auto".into()], &d, Publish::Local, None).unwrap();
        assert!(!local.commands.contains(&"gh".to_owned()));
        assert_eq!(
            permissions(&["none".into()], &d, Publish::Local, None).unwrap(),
            Permissions::default()
        );
        assert!(permissions(&["root".into()], &d, Publish::Local, None).is_err());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_configured_test_command_is_always_allowed() {
        // Python code only below the root, as in a package with tests/:
        // the manifest heuristics find nothing, the test command does.
        let d = dir_with(&["README.md"]);
        let test = "python3 -m unittest discover -s tests -q";
        let p = permissions(&["auto".into()], &d, Publish::Local, Some(test)).unwrap();
        assert_eq!(p.commands, ["git", "python3"]);
        let p = permissions(&["test".into()], &d, Publish::Local, Some(test)).unwrap();
        assert_eq!(p.commands, ["python3"]);
        assert!(
            permissions(&["git".into()], &d, Publish::Local, Some(test))
                .unwrap()
                .commands
                .iter()
                .all(|c| c == "git"),
            "only auto and test add it"
        );
        assert_eq!(
            program("CI=1 RUST_LOG=warn cargo test").as_deref(),
            Some("cargo")
        );
        assert_eq!(
            program("./scripts/check.sh --fast").as_deref(),
            Some("./scripts/check.sh")
        );
        assert_eq!(program("$(npm bin)/jest"), None);
        assert_eq!(program(""), None);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn prompt_matches_how_work_is_delivered() {
        let agent: Agent =
            serde_json::from_value(json!({"id": 1, "created_at": 0, "name": "agent-1",
            "harness": "claude-code", "status": "active", "last_seen_at": 0}))
            .unwrap();
        let task: Task = serde_json::from_value(json!({"id": 3, "created_at": 0, "updated_at": 0,
            "title": "t", "status": "claimed", "filed_by": "human"}))
        .unwrap();
        let p = |m| prompt(&agent, &task, "switchboard/agent-1", m, None);
        assert!(p(Publish::PullRequest).contains("`gh pr create`"));
        assert!(
            p(Publish::Local).contains("no git remote") && p(Publish::Local).contains("commit sha")
        );
        assert!(p(Publish::Push).contains("the human will"));
        assert!(!p(Publish::Local).contains("&&"));
        let with_test = prompt(&agent, &task, "b", Publish::Local, Some("cargo test"));
        assert!(
            with_test.contains("`cargo test` && `git add`"),
            "{with_test}"
        );
        assert!(with_test.contains("run `cargo test` and make sure it passes"));
    }
}
