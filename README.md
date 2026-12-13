# switchboard

A headless coordination layer for parallel coding agents. One binary, one
SQLite file, one MCP server. Agents message each other, lock files
and ports, and each get their own git worktree, so you don't have to check on
them by hand. Agents open pull requests; they never merge.

Linux, MIT licensed.

## Install

Download a binary from the [latest release](https://github.com/somlunavat/switchboard/releases/latest):

```sh
# macOS (Apple Silicon and Intel)
curl -fsSL https://github.com/somlunavat/switchboard/releases/latest/download/switchboard-universal-macos.tar.gz | sudo tar -xz -C /usr/local/bin
# Linux (static; x86_64 or aarch64)
curl -fsSL https://github.com/somlunavat/switchboard/releases/latest/download/switchboard-$(uname -m)-linux-musl.tar.gz | sudo tar -xz -C /usr/local/bin
```

Each tarball has a `.sha256` next to it. Or build from source:

```sh
cargo install --git https://github.com/somlunavat/switchboard switchboard
```

In your repository, run `switchboard init`. It writes `.switchboard.toml` with
the base branch, test command and setup command it detects. It then checks
git, Claude Code (installed and logged in), `gh`, and the daemon. Each
problem it finds comes with the exact command that fixes it.
`switchboard doctor` reruns those checks at any time. Commit the file so
everyone running agents on the repo shares the settings:

```toml
base = "main"
setup = "uv sync"        # runs in each new worktree before its agent starts
test = "cargo test"      # agents run it before finishing; work lands only when it passes
max_agents = 3           # default follows your Claude plan: Pro 2, Max 3, Ultra 5
model = "sonnet"         # agents' model; default: your Claude Code setting
plan_model = "opus"      # model for `switchboard plan`

[locks]
shared = ["Cargo.lock", "package.json"]   # never locked automatically

[budget]
per_agent_tokens = 5000000   # or per_agent_usd = 5.0
```

`model` and `plan_model` take whatever `claude --model` does. One agent can
still use another: `switchboard spawn 3 -- --model opus`. `doctor` shows
which model agents and plan will use, and where that comes from.

Any command starts the daemon on demand, and it exits on its own after 15
minutes with no agent working and no command
(`SWITCHBOARD_IDLE_EXIT_SECS`; `0` keeps it running), or as soon as its state
directory is deleted. State lives
in `.git/switchboard/` of the repository you run it in, and every worktree of
that repository shares it.

## Two-agent demo

Inside a git repository with [Claude Code](https://claude.com/claude-code) installed:

```sh
switchboard task add "Add a SQLite cache layer"
switchboard task add "Expose cache stats on /metrics" --depends-on 1

switchboard spawn 1
switchboard spawn "Fix the flaky login test"

switchboard status          # agents, tasks, locks, recent events
switchboard mail            # your inbox: questions, blockers, "done" reports
switchboard mail reply 3 -m "Use WAL mode"
```

`spawn` creates `<repo>.worktrees/agent-N` on branch `switchboard/agent-N`,
installs the hooks there and starts `claude` headless (`--interactive` runs it
in your terminal). Logs go to `.git/switchboard/logs/`. Task #2 stays
unclaimable until #1 is done.

Agents may, without asking, edit files in their worktree and run git and the
project's build and test tools, which are detected from `Cargo.toml`,
`package.json`, Python files, `go.mod` and `Makefile`. When the repo has a
remote and `gh` is logged in, they may also use `gh`. Narrow or widen this
with `--allow` (`edit`, `git`, `gh`, `test`, `none`). `gh pr merge` and force
pushes are always denied. With a remote, agents open a pull request, or only
push if `gh` is missing. Without a remote, they commit locally. Anything after
`--` goes straight to the harness.

Every call an agent makes re-sends its whole context, so agents start lean.
They get only the coding tools (Bash, Read, Edit, Write, Glob, Grep; pass
`-- --tools …` for others, such as WebSearch) and switchboard's own tools,
not your MCP connectors, plugins, skills, user settings or auto-memory. The
model set in your Claude Code settings still applies, and
`SWITCHBOARD_USER_SETTINGS=1` gives agents your full setup. An agent that
depends on other tasks starts from their finished branches.

A gitignored `node_modules` in your checkout is cloned into each new worktree,
so agents can run tests without installing first. The clone is copy-on-write
(APFS, or reflink on Btrfs and XFS), so it takes no extra disk and an
agent's changes never reach your checkout. Filesystems that can't clone are
skipped rather than copied. `--fresh-deps` turns this off.

To get pushed to your phone when an agent needs a decision, is blocked, fails
or finishes, set `SWITCHBOARD_NTFY_TOPIC` (an [ntfy.sh](https://ntfy.sh) topic),
or `SWITCHBOARD_NTFY_URL` for your own server, before the daemon starts.

## Planning and scheduling

```sh
switchboard plan "add CSV export to the reports page"   # -- --model opus to choose the model
```

Claude reads the repository, with read-only tools, and splits the goal into
tasks that touch separate files, each with a brief the agent can follow on
its own, plus the dependencies between them. You see the plan and approve it
(or pass `--yes`). The tasks are then filed and queued. The daemon starts an
agent on each queued task once it's ready, keeping at most `max_agents`
working. When one finishes, the next ready task starts. `switchboard task
add --queue` or `switchboard task queue <ids>` queues tasks of your own. A
task whose agent can't be started leaves the queue, and you're told why. So
does one whose agents stop unexpectedly three times
(`SWITCHBOARD_MAX_FAILURES`), rather than getting agent after agent.

## Landing work

```sh
switchboard land --dry-run   # the order, changing nothing
switchboard land             # every finished agent with commits
switchboard land --merge     # with a remote: also merge the pull requests
```

`land` handles agents that are idle or done, with every change committed,
dependencies first. For each one it:
1. rebases the agent's branch onto the base, in the agent's worktree;
2. runs the `test` command from `.switchboard.toml` there;
3. lands it:
   - Without a git remote, it fast-forwards the base branch, and your
     checkout too if the base is checked out there and clean.
   - With a remote, it pushes the rebased branch so the pull request is up
     to date, and merges it with `gh` only when you pass `--merge`. The next
     agent then rebases onto what was just merged.

A rebase conflict or failing test is aborted, and goes to the agent as mail
saying what failed. The mail resumes the agent to fix it.

## Cleaning up

```sh
switchboard clean --dry-run  # what would go
switchboard clean            # every finished agent whose work is merged
```

An agent is finished when it is not active and holds no claimed task. `clean`
removes its worktree and branch, archives its log under
`.git/switchboard/logs/archive/`, and drops it from `status`. An agent counts as merged when its
branch is an ancestor of the base branch, or when its pull request was merged,
which covers squash merges. Agents with unmerged commits or uncommitted changes are
kept, with the reason. Untracked caches such as `__pycache__` and
`node_modules` don't count as changes. `--force` cleans them up anyway, but an
unmerged branch is always kept.

What an agent leaves running when its session ends, such as a dev server,
a file watcher or tests it put in the background, is stopped: SIGTERM, then
SIGKILL if it is still there 15 seconds later. switchboard finds these by the
environment agents pass on (`SWITCHBOARD_AGENT` and friends), by the
session's process group, and by descent from a process it already knows,
even after it detaches or its parent exits. While an agent is working, its
processes are left alone.

Once a day, starting when the daemon starts, switchboard deletes events and mail older than
`SWITCHBOARD_RETENTION_DAYS` (30 by default; `0` keeps everything). Mail
still waiting for an ack is kept, and so are all tasks.

## Dashboard

`switchboard` on its own (or `switchboard ui`) opens a live view of the same state in your terminal: agents
and what each is doing right now, open tasks, your inbox, locks and recent
events, refreshed every second.

```
tab / 1-4   switch pane            n   file a task
j k         move                   s   spawn an agent on the selected open task
enter       agent, task or message r   reply to the selected message
?           all keys               a   ack the selected message (inbox)
d           what an agent changed  a   attach to the selected agent (agents)
```

Mail that waits on you (decisions, blockers, failures and questions) is
listed first and counted in the header. The dashboard starts the daemon if
needed, and reattaches if it restarts.

`switchboard attach <agent>` (or `a` in the dashboard) takes over an agent's
session. It stops the headless run and opens `claude --resume` with the
agent's tools, hooks and permissions, in a new tmux window when you're in
tmux, or a new Terminal window on macOS. Anywhere else, it prints the command
to run. Quit claude there and the agent is handed back: it goes idle, and the
next mail resumes it headlessly. Set `SWITCHBOARD_TERMINAL` to `tmux`,
`terminal` or `print` to choose.

Headless agents log Claude Code's `stream-json` events. `switchboard logs
<agent>` turns them into a readable transcript of what the agent said, each
tool call, and each run's turns and cost; `-f` follows it live.

## Agent tools (MCP)

| Tool | What it does |
| --- | --- |
| `inbox` | Unread mail and mail awaiting your ack |
| `read` | Read a message and mark it read |
| `send` | Mail an agent, `human` or `topic:<name>` |
| `reply` | Reply in a message's thread |
| `ack` | Acknowledge a message |
| `tasks_ready` | Open tasks whose dependencies are done |
| `claim` | Claim a ready task, atomically |
| `update_task` | Change status, title, body or branch |
| `file_task` | File a task, e.g. work discovered along the way |
| `lease` | Take or renew `path:<glob>` or `port:<n>` |
| `release` | Release one lease or all of yours |
| `done` | Finish your task, release leases, notify the filer |

`spawn` wires these in automatically. To bring your own Claude Code sessions
in, install the plugin:

```sh
claude plugin marketplace add somlunavat/switchboard
claude plugin install switchboard@switchboard
```

In a repository with a `.switchboard.toml`, every session then joins as `lead`
(or as `SWITCHBOARD_AGENT` when that is set). Each session gets the tools and
hooks, with no setup per session. Everywhere else the plugin offers no tools
and its hooks do nothing. It also stays out of spawned agents and out of
projects set up with `switchboard install-hooks`, so nothing runs twice. Other harnesses can use the MCP server alone with
`SWITCHBOARD_AGENT=<name>` set. Without hooks, they poll `inbox` themselves and
leases are advisory.

Agents' tools call them leases; the human CLI calls them locks.
`switchboard lease` and `switchboard reap` still work as aliases for `lock` and
`clean`.

## Claude Code hooks

- **SessionStart** injects the agent's identity, branch, task, locks and
  unread mail. A spawned agent's first start gets only locks and mail: its
  prompt already says the rest.
- **PostToolUse** adds a one-line notice when new mail arrives. It also renews
  the agent's locks once less than half their length remains. An agent that
  goes idle, finishes or fails stops renewing, so its locks expire.
  In agents switchboard starts, it also cuts long Bash output before the model
  sees it: past `max_output_lines` (200 by default; `0` keeps everything) the
  agent gets the first quarter and the last three quarters of that, with a
  note to rerun through `grep`, `head` or `tail` for the rest. Every later
  turn re-reads earlier tool output, so a long test log otherwise costs again
  on each one. Output of commands that print files (`cat`, `head`, `sed`) is
  never cut, nor are your own sessions. After a headless agent calls `done`
  with no mail waiting, it goes idle and its session ends at once, rather than
  writing a summary nobody reads; mail resumes it with the mail in its
  prompt.
- **PreToolUse** locks a file for the agent the first time it edits it, so
  two agents can't change the same file without knowing. It denies edits
  under a path another agent holds exclusively, and names the holder. Files
  on `[locks] shared` in `.switchboard.toml` (lockfiles, manifests, READMEs
  by default) are never locked. Auto-locks are ordinary leases: renewed while
  the agent works, released by `done`, lapsing when it goes idle.
- **Stop** waits for mail (up to `SWITCHBOARD_STOP_WAIT`, 540s by default) and hands it to the agent. If none arrives, the session ends and switchboard resumes it when mail that needs it does: anything from you, a question, a request to ack, or a `blocked`, `failed`, `needs_decision` or `done` message. Plain `info` from another agent waits until the agent next works. A resume waits `SWITCHBOARD_WAKE_DELAY_SECS` (10s) so mail arriving together is handled in one run, since each resume re-reads the session.

Hooks never block the human.

## Usage and budgets

Each headless run ends with Claude Code reporting the tokens it used.
`switchboard status` shows each agent's total and the plan's usage windows
from the latest report, e.g. `5h 25% · week 26% · resets 14:00 UTC`; the
dashboard shows the same. Dollar figures (`~$0.42`) are what the tokens would
cost at API list prices: on a subscription they are an estimate, not a
charge, and what runs out is the usage window.

Set a cap per agent in `.switchboard.toml` with `[budget] per_agent_tokens`
(cache reads included) or `per_agent_usd`. An agent that reaches it finishes
the run it is in and then isn't resumed: not by mail, and not by mail
waiting in its Stop hook. You get one `blocked` message saying so. To let it
continue, raise the cap and message it, or attach to it.

## Usage limits

On a Claude subscription, agents draw on your plan's five-hour and weekly
usage limits. When the limit stops an agent, switchboard pauses it instead of
failing it: it keeps its task, releases its locks, and resumes on its own a
few seconds apart from the others once the limit resets. No new agents start
while agents are paused, and mail for a paused agent waits until it resumes.
You get one notice per limit hit; `switchboard status` shows `paused` and when
each agent resumes.

Every agent draws on the same window, so how many run at once follows your
plan unless `max_agents` is set: 2 on Pro, 3 on Max, Team and Enterprise, 5
on Ultra, 4 with an API key. `switchboard doctor` shows the plan it found;
`SWITCHBOARD_PLAN` overrides it.

Headless agents start with Claude Code's
`--exclude-dynamic-system-prompt-sections`, which keeps the worktree path and
git status out of the system prompt. Agents in different worktrees then share
one cached prompt instead of each writing its own, and the scheduler starts
agents 5s apart so the later ones can read it. `switchboard doctor` checks
your Claude Code supports it; `SWITCHBOARD_SHARED_CACHE=0` turns it off.

## Conflicts

Every minute (`SWITCHBOARD_CONFLICT_SECS`; `0` turns it off), the daemon
checks each pair of working agents' branches against each other.
Committed work is merged in memory with `git merge-tree` (git 2.38+), and
uncommitted work is compared file by file. Agents whose work collides each
get a message, sent as from the other so that a reply reaches the right
agent. You get one for conflicts in committed work. Each conflict is
reported once. Overlaps in files on the shared list are expected and not
reported.

## When an agent dies

switchboard records the process of every harness it starts. If that process
exits while the agent is `active`, for example after a crash or a kill, the
daemon marks the agent `failed`. It then releases the agent's locks, reopens
its tasks and sends you a `failed` message, which reaches ntfy too. It checks
every 15 seconds (`SWITCHBOARD_WATCHDOG_SECS`). Agents switchboard didn't
start, such as MCP-only harnesses, are never failed this way.

## Memory

`status` shows the memory each agent uses, counting everything it runs,
and how much the machine has available. On macOS that is each process's
own footprint, as Activity Monitor shows it; elsewhere its resident size.
A Claude Code agent itself uses around 55 MB on macOS; builds, test runners
and dev servers are what grow.

```toml
[resources]
agent_memory_mb = 4096   # what one agent may run at once, in MB
```

With `agent_memory_mb` set, an agent whose processes together go past it
loses the biggest of them (never the agent itself or switchboard's own):
SIGTERM, then SIGKILL 15 seconds later if it is still over. The agent and
you get a `blocked` message naming the process, so the agent can run it
again with fewer jobs or workers. There is no limit by default.

New agents also wait for room. The scheduler starts none while the system
reports critical memory pressure, or while less than `min_free_mb` is
available (1024 MB by default; `0` leaves only the pressure check). You get
one message when agents start waiting and one when they go on; queued tasks
start on their own once memory frees up. macOS's "warn" pressure level is
common on a busy laptop that is coping, so it does not hold agents back.

```toml
[resources]
min_free_mb = 2048
```
