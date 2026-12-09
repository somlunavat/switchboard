//! switchboard: one binary, one SQLite file, one MCP server for coordinating
//! parallel coding agents.

mod cli;
mod client;
mod daemon;
mod deps;
mod harness;
mod hooks;
mod lean;
mod mcp;
mod notify;
mod paths;
mod reap;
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
    #[command(subcommand)]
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
    Mcp,
    /// Handle a Claude Code hook event (called by Claude Code).
    #[command(hide = true)]
    Hook { event: hooks::Event },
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
        /// Commit or branch the worktree starts from.
        #[arg(long, default_value = "HEAD")]
        base: String,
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
    /// Take, release and list leases (default: list).
    Lease {
        #[command(subcommand)]
        cmd: Option<LeaseCmd>,
    },
    /// Agents, open tasks, leases and recent events.
    Status,
    /// Clean up finished agents whose work is merged: remove the worktree
    /// and branch, archive the log, and drop them from status.
    Reap {
        /// Only these agents (default: every agent not active or mid-task).
        agents: Vec<String>,
        /// Branch the work must be merged into (default: the main worktree's).
        #[arg(long)]
        base: Option<String>,
        /// Reap unmerged or dirty agents too. Unmerged branches are kept.
        #[arg(long)]
        force: bool,
        /// Show what would be reaped without changing anything.
        #[arg(long, short = 'n')]
        dry_run: bool,
    },
    /// Live terminal dashboard: watch agents, read and answer mail, file and
    /// spawn tasks.
    Ui,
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
    },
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
enum LeaseCmd {
    /// Active leases.
    List,
    /// Take or renew a lease (path:<glob> or port:<n>).
    Take {
        resource: String,
        #[arg(long)]
        shared: bool,
        #[arg(long, default_value_t = 1800)]
        ttl: i64,
    },
    /// Release one lease, or all of yours.
    Release { resource: Option<String> },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Hooks fail open: a broken coordinator must not wedge an agent.
    if let Cmd::Hook { event } = cli.cmd {
        if let Err(e) = hooks::run(event) {
            eprintln!("switchboard hook: {e:#}");
        }
        return ExitCode::SUCCESS;
    }
    if matches!(
        cli.cmd,
        Cmd::Task(_) | Cmd::Mail { .. } | Cmd::Lease { .. } | Cmd::Status | Cmd::Reap { .. }
    ) {
        default_sigpipe();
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
/// dashboard and spawn keep ignoring it: they write to sockets and pipes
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

fn run(cli: Cli) -> Result<()> {
    let home = paths::home()?;
    let me = cli.agent.clone().unwrap_or_else(|| HUMAN.to_owned());
    let connect = || Client::connect(&home, &me);
    match cli.cmd {
        Cmd::Hook { .. } => unreachable!("handled in main"),
        Cmd::Daemon { stop: false } => daemon::run(&home),
        Cmd::Daemon { stop: true } => stop_daemon(&home),
        Cmd::Mcp => mcp::Server::new(cli.agent, home).serve(),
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
                } => {
                    let t = c.get(
                        "file_task",
                        json!({ "title": title, "body": body, "parent_id": parent, "depends_on": depends_on }),
                    )?;
                    cli::print_task(&t);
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
        Cmd::Lease { cmd } => {
            let mut c = connect()?;
            match cmd.unwrap_or(LeaseCmd::List) {
                LeaseCmd::List => cli::print_leases(&c.get::<Vec<_>>("lease_list", Value::Null)?),
                LeaseCmd::Take {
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
                LeaseCmd::Release { resource } => {
                    let r = c.call("release", json!({ "resource": resource }))?;
                    println!("released {}", r["released"]);
                }
            }
            Ok(())
        }
        Cmd::Reap {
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
            tui::run(&home, &me)
        }
        Cmd::Status => {
            cli::print_status(&connect()?.get("status", Value::Null)?);
            Ok(())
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
