//! Harness adapters. Everything harness-specific lives behind [`Harness`],
//! so adding one never touches the store or the daemon.

use std::env;
use std::fs::{self, OpenOptions};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use switchboard_core::model::Agent;

use crate::paths;

/// What an agent may do without asking, in harness-neutral terms. Each
/// adapter maps it onto its own permission flags.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permissions {
    /// Edit files in its worktree.
    pub edit: bool,
    /// Commands it may run with any arguments (git, cargo, ...).
    pub commands: Vec<String>,
}

/// Commands no agent may run, whatever it is allowed: agents open pull
/// requests, they never merge or rewrite shared history.
pub const DENIED: &[&str] = &[
    "gh pr merge",
    "git push --force",
    "git push -f",
    "git push --force-with-lease",
];

/// How an agent was launched, saved so a resume launches it the same way.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Saved {
    pub args: Vec<String>,
    #[serde(default)]
    pub permissions: Permissions,
}

/// How to run an agent session.
pub struct Launch<'a> {
    pub home: &'a Path,
    pub agent: &'a Agent,
    pub prompt: &'a str,
    /// Extra harness arguments, kept across resumes.
    pub args: &'a [String],
    pub permissions: &'a Permissions,
    /// Run attached to this terminal instead of headless in the background.
    pub interactive: bool,
}

pub trait Harness {
    fn name(&self) -> &'static str;
    /// Start a new session. Headless launches return the detached process;
    /// interactive launches replace this process and only return on error.
    fn launch(&self, l: &Launch) -> Result<Option<Child>>;
    /// Continue a saved session headless, with `l.prompt` as the next turn.
    fn resume(&self, l: &Launch, session_id: &str) -> Result<Child>;
    /// Install whatever makes the harness talk to switchboard in `dir`.
    fn install_hooks(&self, dir: &Path) -> Result<()>;
}

pub fn get(name: &str) -> Result<Box<dyn Harness>> {
    match name {
        "claude-code" | "claude" => Ok(Box::new(ClaudeCode)),
        other => bail!(
            "no harness adapter `{other}`; available: claude-code. Other harnesses can use `switchboard mcp` directly"
        ),
    }
}

/// Resume an idle agent's session because mail arrived.
pub fn resume(home: &Path, agent: &Agent, prompt: &str) -> Result<Child> {
    let session = agent
        .session_id
        .as_deref()
        .ok_or_else(|| anyhow!("agent `{}` has no saved session", agent.name))?;
    let saved = load(home, &agent.name);
    get(&agent.harness)?.resume(
        &Launch {
            home,
            agent,
            prompt,
            args: &saved.args,
            permissions: &saved.permissions,
            interactive: false,
        },
        session,
    )
}

/// A shell command that resumes `agent`'s session interactively, with its
/// hooks, tools and permissions, and hands it back with `switchboard
/// detach` when the human quits.
pub fn attach_command(home: &Path, agent: &Agent) -> Result<String> {
    if agent.harness != "claude-code" {
        bail!("attach supports claude-code agents only");
    }
    let session = agent
        .session_id
        .as_deref()
        .ok_or_else(|| anyhow!("agent `{}` has no saved session", agent.name))?;
    let saved = load(home, &agent.name);
    let mut cmd = ClaudeCode.command(&Launch {
        home,
        agent,
        prompt: "",
        args: &saved.args,
        permissions: &saved.permissions,
        interactive: true,
    })?;
    cmd.args(["--resume", session]);
    let mut line = String::new();
    if let Some(dir) = cmd.get_current_dir() {
        line.push_str(&format!(
            "cd {} && ",
            shell_quote(&dir.display().to_string())
        ));
    }
    line.push_str("env");
    for (k, v) in cmd.get_envs() {
        if let Some(v) = v {
            line.push_str(&format!(
                " {}={}",
                k.to_string_lossy(),
                shell_quote(&v.to_string_lossy())
            ));
        }
    }
    for part in std::iter::once(cmd.get_program()).chain(cmd.get_args()) {
        line.push(' ');
        line.push_str(&shell_quote(&part.to_string_lossy()));
    }
    line.push_str(&format!(
        "; SWITCHBOARD_HOME={} {} detach {}",
        shell_quote(&home.display().to_string()),
        shell_quote(&exe()?),
        shell_quote(&agent.name)
    ));
    Ok(line)
}

/// Environment for an agent's harness process.
pub fn agent_env(home: &Path, agent: &Agent, headless: bool) -> Vec<(String, String)> {
    let mut env_vars = vec![
        ("SWITCHBOARD_AGENT".into(), agent.name.clone()),
        ("SWITCHBOARD_HOME".into(), home.display().to_string()),
        (
            "CARGO_TARGET_DIR".into(),
            home.join("target").join(&agent.name).display().to_string(),
        ),
    ];
    if let Some(wt) = &agent.worktree_path {
        env_vars.push(("SWITCHBOARD_WORKTREE".into(), wt.clone()));
    }
    if headless {
        env_vars.push(("SWITCHBOARD_HEADLESS".into(), "1".into()));
    }
    // Per-agent target dirs lose cargo's incremental reuse; sccache restores
    // sharing across them. pnpm and uv already share their global caches.
    if env::var_os("RUSTC_WRAPPER").is_none() && on_path("sccache") {
        env_vars.push(("RUSTC_WRAPPER".into(), "sccache".into()));
    }
    env_vars
}

fn args_file(home: &Path, agent: &str) -> PathBuf {
    home.join("agents").join(format!("{agent}.json"))
}

pub fn save(home: &Path, agent: &str, saved: &Saved) -> Result<()> {
    let path = args_file(home, agent);
    fs::create_dir_all(path.parent().expect("has parent"))?;
    fs::write(path, serde_json::to_vec(saved)?)?;
    Ok(())
}

fn load(home: &Path, agent: &str) -> Saved {
    let Ok(bytes) = fs::read(args_file(home, agent)) else {
        return Saved::default();
    };
    serde_json::from_slice(&bytes)
        // Before permissions were saved, the file held only the args.
        .or_else(|_| {
            serde_json::from_slice(&bytes).map(|args| Saved {
                args,
                ..Default::default()
            })
        })
        .unwrap_or_default()
}

/// Drop an agent's saved arguments once it is reaped.
pub fn forget(home: &Path, agent: &str) {
    let _ = fs::remove_file(args_file(home, agent));
}

pub fn log_path(home: &Path, agent: &str) -> PathBuf {
    home.join("logs").join(format!("{agent}.log"))
}

fn on_path(bin: &str) -> bool {
    env::var_os("PATH").is_some_and(|p| env::split_paths(&p).any(|d| d.join(bin).is_file()))
}

fn exe() -> Result<String> {
    Ok(env::current_exe()?.display().to_string())
}

/// Run `cmd` detached from this process, output appended to the agent's log.
fn spawn_detached(mut cmd: Command, home: &Path, agent: &str) -> Result<Child> {
    let log = log_path(home, agent);
    fs::create_dir_all(log.parent().expect("has parent"))?;
    let out = OpenOptions::new().create(true).append(true).open(&log)?;
    // SAFETY: the hook only calls fcntl and close, which are async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            close_inherited_fds();
            Ok(())
        });
    }
    cmd.stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        .process_group(0)
        .spawn()
        .with_context(|| format!("failed to start {:?}", cmd.get_program()))
}

/// In a child about to exec: close every descriptor above stderr that is
/// not close-on-exec. Those can only be pipe ends another thread created
/// while this child forked (pipes cannot be made close-on-exec atomically
/// on macOS). An agent runs for hours; holding the write end of, say, a
/// `git` call's output would keep that call, and the daemon thread waiting
/// on it, from ever finishing.
fn close_inherited_fds() {
    unsafe extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        fn close(fd: i32) -> i32;
        fn getdtablesize() -> i32;
    }
    const F_GETFD: i32 = 1;
    const FD_CLOEXEC: i32 = 1;
    // SAFETY: plain syscalls on descriptor numbers; a closed or invalid
    // descriptor only makes fcntl fail.
    unsafe {
        let max = getdtablesize().clamp(0, 65_536);
        for fd in 3..max {
            let flags = fcntl(fd, F_GETFD);
            if flags >= 0 && flags & FD_CLOEXEC == 0 {
                close(fd);
            }
        }
    }
}

// ---- Claude Code -------------------------------------------------------------

pub struct ClaudeCode;

pub const HOOK_EVENTS: &[(&str, Option<&str>, &str, Option<u64>)] = &[
    ("SessionStart", None, "session-start", None),
    ("PostToolUse", Some("*"), "post-tool-use", None),
    (
        "PreToolUse",
        Some("Edit|Write|MultiEdit|NotebookEdit"),
        "pre-tool-use",
        None,
    ),
    // Must outlast the Stop hook's mail wait (SWITCHBOARD_STOP_WAIT, default 540s).
    ("Stop", None, "stop", Some(600)),
];

impl ClaudeCode {
    fn command(&self, l: &Launch) -> Result<Command> {
        let wt = l
            .agent
            .worktree_path
            .as_deref()
            .ok_or_else(|| anyhow!("agent `{}` has no worktree", l.agent.name))?;
        let env_vars = agent_env(l.home, l.agent, !l.interactive);
        let mcp = json!({ "mcpServers": { "switchboard": {
            "command": exe()?,
            "args": ["mcp"],
            "env": env_vars.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<_, _>>(),
        }}});
        let mut cmd =
            Command::new(env::var("SWITCHBOARD_CLAUDE_BIN").unwrap_or_else(|_| "claude".into()));
        cmd.current_dir(wt)
            .envs(env_vars)
            .args(["--mcp-config", &mcp.to_string()])
            .args(claude_permissions(l.permissions, l.args))
            .args(l.args);
        Ok(cmd)
    }
}

impl Harness for ClaudeCode {
    fn name(&self) -> &'static str {
        "claude-code"
    }

    fn launch(&self, l: &Launch) -> Result<Option<Child>> {
        let mut cmd = self.command(l)?;
        if l.interactive {
            cmd.arg(l.prompt);
            return Err(cmd.exec()).context("failed to exec claude");
        }
        cmd.args(["-p", l.prompt]).args(headless_flags(l.args));
        headless_env(&mut cmd);
        spawn_detached(cmd, l.home, &l.agent.name).map(Some)
    }

    fn resume(&self, l: &Launch, session_id: &str) -> Result<Child> {
        let mut cmd = self.command(l)?;
        cmd.args(["--resume", session_id, "-p", l.prompt])
            .args(headless_flags(l.args));
        headless_env(&mut cmd);
        spawn_detached(cmd, l.home, &l.agent.name)
    }

    /// Merge switchboard's hooks into `.claude/settings.local.json`, replacing any
    /// earlier switchboard entries and keeping everything else.
    fn install_hooks(&self, dir: &Path) -> Result<()> {
        let path = dir.join(".claude").join("settings.local.json");
        let mut settings: Value = match fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .with_context(|| format!("{} is not valid JSON", path.display()))?,
            Err(_) => json!({}),
        };
        let exe = shell_quote(&exe()?);
        let obj = settings
            .as_object_mut()
            .ok_or_else(|| anyhow!("{} must hold a JSON object", path.display()))?;
        let hooks = obj
            .entry("hooks")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| anyhow!("`hooks` in {} must be an object", path.display()))?;
        for (event, matcher, arg, timeout) in HOOK_EVENTS {
            let list = hooks.entry(*event).or_insert_with(|| json!([]));
            let Some(list) = list.as_array_mut() else {
                bail!("`hooks.{event}` in {} must be an array", path.display());
            };
            list.retain(|entry| !is_switchboard_entry(entry));
            let mut hook = json!({ "type": "command", "command": format!("{exe} hook {arg}") });
            if let Some(t) = timeout {
                hook["timeout"] = json!(t);
            }
            let mut entry = json!({ "hooks": [hook] });
            if let Some(m) = matcher {
                entry["matcher"] = json!(m);
            }
            list.push(entry);
        }
        fs::create_dir_all(path.parent().expect("has parent"))?;
        fs::write(&path, serde_json::to_string_pretty(&settings)? + "\n")?;
        exclude_from_git(dir, ".claude/settings.local.json");
        Ok(())
    }
}

/// Flags for headless runs. They log stream-json events, which `activity`
/// reads, unless the user chose an output format. They keep per-machine
/// details (the worktree path, git status) out of the system prompt, so
/// agents in different worktrees share its prompt cache rather than each
/// writing their own. And they keep the user's own setup out: an agent
/// gets only switchboard's MCP server and the project's settings, not the
/// user's connectors, plugins and skills, which put thousands of tokens of
/// tools into every call (and mail and drives within an agent's reach). The
/// user's chosen model still applies. SWITCHBOARD_USER_SETTINGS=1 opts out.
fn headless_flags(extra: &[String]) -> Vec<String> {
    let has = |flag: &str| extra.iter().any(|a| a.starts_with(flag));
    let mut out: Vec<String> = Vec::new();
    if !has("--output-format") {
        out.extend(["--output-format", "stream-json", "--verbose"].map(String::from));
    }
    if env::var("SWITCHBOARD_SHARED_CACHE").map_or(true, |v| v != "0") {
        out.push(SHARED_CACHE_FLAG.to_owned());
    }
    if !has("--tools") {
        out.extend(["--tools".to_owned(), AGENT_TOOLS.to_owned()]);
    }
    out.extend(isolation_flags(extra));
    out
}

/// The built-in tools a headless agent gets: what coding needs. Claude
/// Code's other two dozen (scheduling, notifications, worktrees, web) put
/// their schemas into every call, and with them present it defers MCP tools
/// behind ToolSearch, costing a call before `done`. `-- --tools …` overrides.
pub const AGENT_TOOLS: &str = "Bash,Read,Edit,Write,Glob,Grep";

/// Environment for headless agents: no auto-memory, whose instructions and
/// index ride along on every call and which a one-task agent never uses.
fn headless_env(cmd: &mut Command) {
    cmd.env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1");
}

/// Flags that keep the user's own Claude Code setup out of a headless run
/// switchboard starts (see `headless_flags`), unless
/// SWITCHBOARD_USER_SETTINGS=1 or the caller chose setting sources.
pub fn isolation_flags(extra: &[String]) -> Vec<String> {
    let has = |flag: &str| extra.iter().any(|a| a.starts_with(flag));
    let mut out = Vec::new();
    if env::var("SWITCHBOARD_USER_SETTINGS").map_or(true, |v| v != "1") {
        out.push("--strict-mcp-config".to_owned());
        if !has("--setting-sources") {
            out.extend(["--setting-sources", "project,local"].map(String::from));
            if !has("--model")
                && env::var_os("ANTHROPIC_MODEL").is_none()
                && let Some(model) = user_model()
            {
                out.extend(["--model".to_owned(), model]);
            }
        }
    }
    out
}

/// `args` with `--model <model>` added when a model is configured and the
/// args don't already choose one.
pub fn with_model(args: &[String], model: Option<&str>) -> Vec<String> {
    let mut out = args.to_vec();
    if let Some(m) = model
        && !args.iter().any(|a| a.starts_with("--model"))
    {
        out.extend(["--model".to_owned(), m.to_owned()]);
    }
    out
}

/// The model a headless run switchboard starts will use, and where that
/// comes from, given the model the project configures.
pub fn effective_model(configured: Option<&str>) -> (String, &'static str) {
    if let Some(m) = configured {
        return (m.to_owned(), ".switchboard.toml");
    }
    if let Ok(m) = env::var("ANTHROPIC_MODEL") {
        return (m, "ANTHROPIC_MODEL");
    }
    match user_model() {
        Some(m) => (m, "your Claude Code settings"),
        None => ("Claude Code's default".to_owned(), "nothing set"),
    }
}

/// The model the user chose in their Claude Code settings, if any.
fn user_model() -> Option<String> {
    let dir = env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| Path::new(&h).join(".claude")))?;
    model_setting(&fs::read(dir.join("settings.json")).ok()?)
}

fn model_setting(raw: &[u8]) -> Option<String> {
    let settings: Value = serde_json::from_slice(raw).ok()?;
    let model = settings["model"].as_str()?.trim();
    (!model.is_empty()).then(|| model.to_owned())
}

/// Claude Code's flag for a system prompt that is the same in every worktree.
pub const SHARED_CACHE_FLAG: &str = "--exclude-dynamic-system-prompt-sections";

/// Claude Code flags for `p`: one `--allowedTools` list (the switchboard
/// tools plus each command), the deny list, and acceptEdits unless the
/// caller chose a permission mode.
fn claude_permissions(p: &Permissions, extra: &[String]) -> Vec<String> {
    let mut out = vec!["--allowedTools".to_owned(), "mcp__switchboard".to_owned()];
    out.extend(p.commands.iter().map(|c| format!("Bash({c} *)")));
    out.push("--disallowedTools".to_owned());
    out.extend(DENIED.iter().map(|c| format!("Bash({c}*)")));
    if p.edit && !extra.iter().any(|a| a.starts_with("--permission-mode")) {
        out.extend(["--permission-mode".to_owned(), "acceptEdits".to_owned()]);
    }
    out
}

/// Whether `dir`'s .claude/settings.local.json already runs switchboard hooks.
pub fn hooks_installed(dir: &Path) -> bool {
    let Ok(raw) = fs::read(dir.join(".claude").join("settings.local.json")) else {
        return false;
    };
    let settings: Value = serde_json::from_slice(&raw).unwrap_or_default();
    settings["hooks"].as_object().is_some_and(|h| {
        h.values()
            .flat_map(|l| l.as_array().into_iter().flatten())
            .any(is_switchboard_entry)
    })
}

fn is_switchboard_entry(entry: &Value) -> bool {
    entry["hooks"].as_array().is_some_and(|hs| {
        hs.iter().any(|h| {
            h["command"]
                .as_str()
                .is_some_and(|c| c.contains("switchboard") && c.contains(" hook "))
        })
    })
}

fn shell_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Keep machine-local files out of commits via the shared `info/exclude`.
fn exclude_from_git(dir: &Path, pattern: &str) {
    let Ok(common) = paths::git(
        Some(dir),
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ) else {
        return;
    };
    let file = Path::new(&common).join("info").join("exclude");
    let current = fs::read_to_string(&file).unwrap_or_default();
    if current.lines().any(|l| l.trim() == pattern) {
        return;
    }
    let sep = if current.is_empty() || current.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let _ = fs::create_dir_all(file.parent().expect("has parent"));
    let _ = fs::write(&file, format!("{current}{sep}{pattern}\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_agents_get_only_switchboard_and_the_project_settings() {
        let flags = headless_flags(&[]);
        let at = |f: &str| flags.iter().position(|x| x == f);
        assert!(at("--strict-mcp-config").is_some(), "{flags:?}");
        let i = at("--setting-sources").expect("setting sources");
        assert_eq!(flags[i + 1], "project,local");
        // The user's own choices win.
        let mine = ["--setting-sources".to_owned(), "user".to_owned()];
        let flags = headless_flags(&mine);
        assert!(
            !flags
                .iter()
                .any(|f| f == "--setting-sources" || f == "--model")
        );
    }

    #[test]
    fn a_configured_model_yields_to_an_explicit_one() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert_eq!(with_model(&[], Some("sonnet")), s(&["--model", "sonnet"]));
        assert_eq!(
            with_model(&s(&["--model", "opus"]), Some("sonnet")),
            s(&["--model", "opus"])
        );
        assert_eq!(
            with_model(&s(&["--model=haiku"]), Some("sonnet")),
            s(&["--model=haiku"])
        );
        assert!(with_model(&[], None).is_empty());
        assert_eq!(effective_model(Some("sonnet")).0, "sonnet");
    }

    #[test]
    fn the_users_model_setting_is_read() {
        assert_eq!(
            model_setting(br#"{"model": "opus"}"#).as_deref(),
            Some("opus")
        );
        assert_eq!(model_setting(br#"{"model": " "}"#), None);
        assert_eq!(model_setting(br#"{"theme": "dark"}"#), None);
        assert_eq!(model_setting(b"not json"), None);
    }

    #[test]
    fn agents_do_not_keep_leaked_pipe_ends() {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        // A pipe whose write end leaked into the child: not close-on-exec,
        // as when another thread forks between pipe() and setting the flag.
        let (mut reader, writer) = std::io::pipe().unwrap();
        unsafe extern "C" {
            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        }
        const F_SETFD: i32 = 2;
        assert_eq!(unsafe { fcntl(writer.as_raw_fd(), F_SETFD, 0) }, 0);
        let home = std::env::temp_dir().join(format!("sb-fds-{}", std::process::id()));
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        let mut child = spawn_detached(cmd, &home, "agent-1").unwrap();
        drop(writer);
        // EOF at once: the long-lived child does not hold the write end.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            tx.send(reader.read_to_end(&mut buf).map(|_| ())).unwrap();
        });
        let got = rx.recv_timeout(std::time::Duration::from_secs(2));
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&home);
        assert!(
            got.is_ok(),
            "the agent process kept the leaked pipe end open"
        );
    }

    #[test]
    fn claude_flags_from_permissions() {
        let p = Permissions {
            edit: true,
            commands: vec!["git".into(), "cargo".into()],
        };
        let flags = claude_permissions(&p, &[]);
        let allowed = &flags[..flags.iter().position(|f| f == "--disallowedTools").unwrap()];
        assert_eq!(
            allowed,
            [
                "--allowedTools",
                "mcp__switchboard",
                "Bash(git *)",
                "Bash(cargo *)"
            ]
        );
        assert!(flags.contains(&"Bash(gh pr merge*)".to_owned()));
        assert!(flags.ends_with(&["--permission-mode".into(), "acceptEdits".into()]));

        // The caller's own permission mode wins.
        let own = ["--permission-mode".to_owned(), "plan".to_owned()];
        assert!(!claude_permissions(&p, &own).contains(&"acceptEdits".to_owned()));
    }

    #[test]
    fn loads_saved_launches_old_and_new() {
        let home = std::env::temp_dir().join(format!("sb-saved-{}", std::process::id()));
        fs::create_dir_all(home.join("agents")).unwrap();
        fs::write(home.join("agents/old.json"), r#"["--model","x"]"#).unwrap();
        assert_eq!(load(&home, "old").args, ["--model", "x"]);
        let saved = Saved {
            args: vec![],
            permissions: Permissions {
                edit: true,
                commands: vec!["git".into()],
            },
        };
        save(&home, "new", &saved).unwrap();
        assert_eq!(load(&home, "new").permissions, saved.permissions);
        let _ = fs::remove_dir_all(home);
    }
}
