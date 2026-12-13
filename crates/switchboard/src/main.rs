//! switchboard: one binary, one SQLite file, one MCP server for coordinating
//! parallel coding agents.

mod account;
mod activity;
mod attach;
mod cli;
mod client;
mod config;
mod conflicts;
mod daemon;
mod deps;
mod doctor;
mod harness;
mod hooks;
mod land;
mod lean;
mod mcp;
mod notify;
mod paths;
mod plan;
mod plugin;
mod procs;
mod reap;
mod resources;
mod spawn;
mod tui;

use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use switchboard_core::HUMAN;

use crate::client::Client;

#[derive(Parser)]
#[command(
    name = "switchboard",
    version,
    about = "Coordination daemon for parallel coding agents"
)]
struct Cli {
    /// Act as this agent (defaults to the human).
    #[arg(
        long = "as",
        global = true,
        env = "SWITCHBOARD_AGENT",
        value_name = "AGENT"
    )]
    agent: Option<String>,
    /// Without a command, opens the dashboard.
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

/// A parsed command line, with the default command filled in.
struct Invocation {
    agent: Option<String>,
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the daemon in the foreground (normally started on demand).
    Daemon {
        /// Stop the running daemon instead.
        #[arg(long)]
        stop: bool,
    },
    /// Serve the agent tools over stdio MCP.
    Mcp {
        /// Started by the Claude Code plugin: serve only sessions that join.
        #[arg(long, hide = true)]
        plugin: bool,
    },
    /// Handle a Claude Code hook event (called by Claude Code).
    #[command(hide = true)]
    Hook {
        event: hooks::Event,
        /// Called from the Claude Code plugin rather than from hooks spawn wrote.
        #[arg(long)]
        plugin: bool,
    },
    /// Set up this repository: detect settings, write .switchboard.toml and
    /// check that agents can run.
    Init {
        /// Rewrite an existing .switchboard.toml.
        #[arg(long)]
        force: bool,
    },
    /// Check that agents can run here, and say how to fix what is wrong.
    Doctor,
    /// Write Claude Code hook config into a project's .claude/settings.local.json.
    InstallHooks {
        /// Project directory (default: current directory).
        dir: Option<PathBuf>,
    },
    /// Start an agent on a task in its own worktree and branch.
    Spawn {
        /// A task id, or free text to file as a new task.
        task: String,
        /// Agent name (default: agent-<n>).
        #[arg(long)]
        name: Option<String>,
        /// Commit or branch the worktree starts from (default: the config's
        /// base, else HEAD).
        #[arg(long)]
        base: Option<String>,
        #[arg(long, default_value = "claude-code")]
        harness: String,
        /// Run attached to this terminal instead of headless in the background.
        #[arg(long, short)]
        interactive: bool,
        /// What the agent may do without asking: auto (edit, git, the
        /// project's test tools, gh when PRs are possible), none, edit,
        /// git, gh, test. Comma-separated.
        #[arg(long, value_delimiter = ',', default_value = "auto")]
        allow: Vec<String>,
        /// Don't clone the main checkout's node_modules into the worktree.
        #[arg(long)]
        fresh_deps: bool,
        /// Extra arguments for the harness, after `--`.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Manage tasks.
    #[command(subcommand)]
    Task(TaskCmd),
    /// Read and send mail (default: show your inbox).
    Mail {
        #[command(subcommand)]
        cmd: Option<MailCmd>,
    },
    /// Take, release and list locks on files and ports (default: list).
    #[command(alias = "lease")]
    Lock {
        #[command(subcommand)]
        cmd: Option<LockCmd>,
    },
    /// Agents, open tasks, locks and recent events.
    Status,
    /// Clean up finished agents whose work is merged: remove the worktree
    /// and branch, archive the log, and drop them from status.
    #[command(alias = "reap")]
    Clean {
        /// Only these agents (default: every agent not active or mid-task).
        agents: Vec<String>,
        /// Branch the work must be merged into (default: the main worktree's).
        #[arg(long)]
        base: Option<String>,
        /// Clean up unmerged or dirty agents too. Unmerged branches are kept.
        #[arg(long)]
        force: bool,
        /// Show what would be cleaned up without changing anything.
        #[arg(long, short = 'n')]
        dry_run: bool,
    },
    /// Live terminal dashboard: watch agents, read and answer mail, file and
    /// spawn tasks.
    Ui,
    /// Split a goal into tasks with Claude, then on approval queue them:
    /// agents start on each as it becomes ready, up to max_agents at once.
    Plan {
        goal: String,
        /// Queue the plan without asking.
        #[arg(long, short)]
        yes: bool,
        /// Extra arguments for claude, after `--` (e.g. -- --model opus).
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Land finished agents' work on the base branch, dependencies first:
    /// rebase, run the test command, then fast-forward the base (no remote)
    /// or push for the pull request. Failures go back to the agent.
    Land {
        /// Only these agents (default: every finished agent with commits).
        agents: Vec<String>,
        /// Also merge the pull requests with gh.
        #[arg(long)]
        merge: bool,
        /// Show the order and what would happen, changing nothing.
        #[arg(long, short = 'n')]
        dry_run: bool,
    },
    /// Take over an agent's session in a new terminal (tmux or Terminal);
    /// quitting it there hands the agent back.
    Attach { agent: String },
    /// Hand an attached agent back (run for you when its terminal session ends).
    Detach { agent: String },
    /// Show what an agent has been doing: its messages and tool calls.
    Logs {
        agent: String,
        /// Keep printing as the agent works.
        #[arg(long, short)]
        follow: bool,
    },
}

#[derive(Subcommand)]
enum TaskCmd {
    /// File a task.
    Add {
        title: String,
        #[arg(long, short, default_value = "")]
        body: String,
        #[arg(long)]
        parent: Option<i64>,
        /// Task ids that must be done first.
        #[arg(long = "depends-on", short = 'd', num_args = 1..)]
        depends_on: Vec<i64>,
        /// Queue it: the daemon starts an agent on it once it is ready and
        /// fewer than max_agents are working.
        #[arg(long, short)]
        queue: bool,
    },
    /// Queue open tasks for the scheduler.
    Queue { ids: Vec<i64> },
    /// List tasks (default: everything not done).
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        ready: bool,
        #[arg(long)]
        all: bool,
    },
    /// Show one task.
    Show { id: i64 },
}

#[derive(Subcommand)]
enum MailCmd {
    /// Unread mail and mail awaiting your ack.
    Inbox,
    /// Read a message.
    Read { id: i64 },
    /// Send a message. The body comes from -m or stdin.
    Send {
        to: String,
        subject: String,
        #[arg(long = "message", short = 'm')]
        body: Option<String>,
        #[arg(long, default_value = "info")]
        kind: String,
        /// Require the recipient to ack.
        #[arg(long)]
        ack: bool,
    },
    /// Reply to a message in its thread.
    Reply {
        id: i64,
        #[arg(long = "message", short = 'm')]
        body: Option<String>,
        #[arg(long, default_value = "info")]
        kind: String,
    },
    /// Acknowledge a message.
    Ack { id: i64 },
}

#[derive(Subcommand)]
enum LockCmd {
    /// Locks held now.
    List,
    /// Take or renew a lock on path:<glob> or port:<n>.
    Take {
        resource: String,
        #[arg(long)]
        shared: bool,
        #[arg(long, default_value_t = 1800)]
        ttl: i64,
    },
    /// Release one lock, or all of yours.
    Release { resource: Option<String> },
}

fn main() -> ExitCode {
    let Cli { agent, cmd } = Cli::parse();
    let cmd = match cmd {
        Some(cmd) => cmd,
        None if std::io::stdout().is_terminal() => Cmd::Ui,
        None => {
            let _ = <Cli as clap::CommandFactory>::command().print_help();
            return ExitCode::SUCCESS;
        }
    };
    let cli = Invocation { agent, cmd };
    // Hooks fail open: a broken coordinator must not wedge an agent.
    if let Cmd::Hook { event, plugin } = cli.cmd {
        if let Err(e) = hooks::run(event, plugin) {
            eprintln!("switchboard hook: {e:#}");
        }
        return ExitCode::SUCCESS;
    }
    if matches!(
        cli.cmd,
        Cmd::Task(_)
            | Cmd::Mail { .. }
            | Cmd::Lock { .. }
            | Cmd::Status
            | Cmd::Clean { .. }
            | Cmd::Doctor
            | Cmd::Logs { .. }
    ) {
        default_sigpipe();
    }
    // The plugin's server starts in every Claude Code session, git
    // repository or not; outside one it serves no tools rather than failing.
    if let Cmd::Mcp { plugin: true } = cli.cmd {
        let (identity, home) = match paths::home() {
            Ok(home) => (plugin::identity(), home),
            Err(_) => (None, PathBuf::new()),
        };
        return match mcp::Server::plugin(identity, home).serve() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("switchboard: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("switchboard: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Rust ignores SIGPIPE, so printing into a closed pipe (`| head`,
/// `| grep -q`) panics. Commands that only print get the default back and
/// exit quietly like other Unix tools. The daemon, MCP server, hooks,
/// dashboard, spawn, plan, land and attach keep ignoring it: they write to sockets and pipes
/// whose readers may go away, and must handle that as an error.
fn default_sigpipe() {
    unsafe extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    // SIGPIPE is 13 and SIG_DFL is 0 on Linux and macOS alike.
    // SAFETY: called once at startup, before any thread is spawned.
    unsafe {
        signal(13, 0);
    }
}

fn run(cli: Invocation) -> Result<()> {
    let home = paths::home()?;
    let me = cli.agent.clone().unwrap_or_else(|| HUMAN.to_owned());
    let connect = || Client::connect(&home, &me);
    match cli.cmd {
        Cmd::Daemon { stop: false } => daemon::run(&home),
        Cmd::Daemon { stop: true } => stop_daemon(&home),
        Cmd::Init { force } => doctor::init(&home, force),
        Cmd::Doctor => doctor::doctor(&home),
        Cmd::Hook { .. } | Cmd::Mcp { plugin: true } => unreachable!("handled in main"),
        Cmd::Mcp { plugin: false } => mcp::Server::new(cli.agent, home).serve(),
        Cmd::InstallHooks { dir } => {
            let dir = match dir {
                Some(d) => d,
                None => std::env::current_dir()?,
            };
            harness::get("claude-code")?.install_hooks(&dir)?;
            println!(
                "wrote {}\nadd the tools to Claude Code with: claude mcp add switchboard -- {} mcp",
                dir.join(".claude/settings.local.json").display(),
                std::env::current_exe()?.display()
            );
            Ok(())
        }
        Cmd::Spawn {
            task,
            name,
            base,
            harness,
            interactive,
            allow,
            fresh_deps,
            args,
        } => spawn::run(
            &home,
            spawn::Options {
                task,
                name,
                base,
                harness,
                interactive,
                allow,
                fresh_deps,
                args,
            },
        ),
        Cmd::Task(cmd) => {
            let mut c = connect()?;
            match cmd {
                TaskCmd::Add {
                    title,
                    body,
                    parent,
                    depends_on,
                    queue,
                } => {
                    let t: switchboard_core::model::Task = c.get(
                        "file_task",
                        json!({ "title": title, "body": body, "parent_id": parent, "depends_on": depends_on }),
                    )?;
                    if queue {
                        c.call("task_queue", json!({ "ids": [t.id] }))?;
                    }
                    cli::print_task(&t);
                }
                TaskCmd::Queue { ids } => {
                    let n: usize = c.get("task_queue", json!({ "ids": ids }))?;
                    println!("queued {n} task(s)");
                }
                TaskCmd::List { status, ready, all } => {
                    let tasks: Vec<_> = c.get(
                        "task_list",
                        json!({ "status": status, "ready": ready, "all": all }),
                    )?;
                    cli::print_tasks(&tasks);
                }
                TaskCmd::Show { id } => cli::print_task(&c.get("task_show", json!({ "id": id }))?),
            }
            Ok(())
        }
        Cmd::Mail { cmd } => {
            let mut c = connect()?;
            match cmd.unwrap_or(MailCmd::Inbox) {
                MailCmd::Inbox => {
                    cli::print_inbox(&c.get::<Vec<_>>("inbox", json!({ "mark_read": true }))?)
                }
                MailCmd::Read { id } => cli::print_message(&c.get("read", json!({ "id": id }))?),
                MailCmd::Send {
                    to,
                    subject,
                    body,
                    kind,
                    ack,
                } => {
                    let m = c.get(
                        "send",
                        json!({ "to": to, "subject": subject, "body": body_or_stdin(body)?, "kind": kind, "ack_required": ack }),
                    )?;
                    cli::print_sent(&m);
                }
                MailCmd::Reply { id, body, kind } => {
                    let m = c.get(
                        "reply",
                        json!({ "id": id, "body": body_or_stdin(body)?, "kind": kind }),
                    )?;
                    cli::print_sent(&m);
                }
                MailCmd::Ack { id } => {
                    c.call("ack", json!({ "id": id }))?;
                    println!("acked #{id}");
                }
            }
            Ok(())
        }
        Cmd::Lock { cmd } => {
            let mut c = connect()?;
            match cmd.unwrap_or(LockCmd::List) {
                LockCmd::List => cli::print_leases(&c.get::<Vec<_>>("lease_list", Value::Null)?),
                LockCmd::Take {
                    resource,
                    shared,
                    ttl,
                } => {
                    let l = c.get(
                        "lease",
                        json!({ "resource": resource, "exclusive": !shared, "ttl_secs": ttl }),
                    )?;
                    cli::print_leases(&[l]);
                }
                LockCmd::Release { resource } => {
                    let r = c.call("release", json!({ "resource": resource }))?;
                    println!("released {}", r["released"]);
                }
            }
            Ok(())
        }
        Cmd::Clean {
            agents,
            base,
            force,
            dry_run,
        } => reap::run(
            &home,
            reap::Options {
                agents,
                base,
                force,
                dry_run,
            },
        ),
        Cmd::Ui => {
            if !std::io::stdout().is_terminal() {
                anyhow::bail!("switchboard ui needs a terminal; use switchboard status instead");
            }
            // Start the daemon if needed; the dashboard then reattaches on
            // its own if it restarts.
            connect()?;
            tui::run(&home, &me)
        }
        Cmd::Status => {
            let mut client = connect()?;
            let status: switchboard_core::model::Status = client.get("status", Value::Null)?;
            // A daemon from before memory reporting answers with an error.
            let memory: Value = client.get("memory", Value::Null).unwrap_or(Value::Null);
            let usages: std::collections::HashMap<
                String,
                (std::time::SystemTime, activity::Usage),
            > = status
                .agents
                .iter()
                .map(|a| {
                    let log = harness::log_path(&home, &a.name);
                    let at = std::fs::metadata(&log)
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::UNIX_EPOCH);
                    (a.name.clone(), (at, activity::usage(&log)))
                })
                .collect();
            let window = activity::window(&usages.values().copied().collect::<Vec<_>>());
            cli::print_status(
                &status,
                |agent| usages.get(agent).map(|u| u.1).filter(|u| u.runs > 0),
                window,
                &memory,
            );
            Ok(())
        }
        Cmd::Plan { goal, yes, args } => {
            plan::run(&mut connect()?, &plan::Options { goal, yes, args })
        }
        Cmd::Land {
            agents,
            merge,
            dry_run,
        } => land::run(
            &mut connect()?,
            &land::Options {
                agents,
                merge,
                dry_run,
            },
        ),
        Cmd::Attach { agent } => {
            let mut c = connect()?;
            let opened = attach::attach(&home, &agent, |op, a| c.get(op, a))?;
            println!("{agent}: {opened}");
            Ok(())
        }
        Cmd::Detach { agent } => {
            connect()?.call("agent_detach", json!({ "name": agent }))?;
            println!("{agent} is back under switchboard; mail resumes it");
            Ok(())
        }
        Cmd::Logs { agent, follow } => {
            let status: switchboard_core::model::Status = connect()?.get("status", Value::Null)?;
            let worktree = status
                .agents
                .iter()
                .find(|a| a.name == agent)
                .and_then(|a| a.worktree_path.clone());
            let log = harness::log_path(&home, &agent);
            activity::print(
                &log,
                worktree.as_deref(),
                follow,
                &mut std::io::stdout().lock(),
            )
        }
    }
}

fn body_or_stdin(body: Option<String>) -> Result<String> {
    if let Some(b) = body {
        return Ok(b);
    }
    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Ok(String::new());
    }
    let mut buf = String::new();
    stdin.read_to_string(&mut buf)?;
    Ok(buf)
}

fn stop_daemon(home: &std::path::Path) -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    match std::os::unix::net::UnixStream::connect(paths::socket(home)) {
        Ok(mut s) => {
            writeln!(s, r#"{{"agent":"human","op":"shutdown"}}"#)?;
            // Wait for the daemon to confirm before reporting.
            BufReader::new(s).read_line(&mut String::new())?;
            println!("daemon stopped");
        }
        Err(_) => println!("no daemon running"),
    }
    Ok(())
}
