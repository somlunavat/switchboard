//! `switchboard init` and `switchboard doctor`: get a repository ready, and
//! say exactly what is wrong when it is not.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Result, bail};
use serde_json::Value;

use crate::client::Client;
use crate::config::{self, Config};
use crate::paths;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Ok,
    /// Works, with a limitation.
    Warn,
    /// Agents cannot run until it is fixed.
    Fail,
}

struct Check {
    level: Level,
    name: &'static str,
    detail: String,
    fix: Option<String>,
}

impl Check {
    fn ok(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            level: Level::Ok,
            name,
            detail: detail.into(),
            fix: None,
        }
    }
    fn warn(name: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            level: Level::Warn,
            name,
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }
    fn fail(name: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            level: Level::Fail,
            name,
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }
}

/// Run every check, print them, and fail if any check failed.
pub fn doctor(home: &Path) -> Result<()> {
    let checks = checks(home);
    print(&checks);
    let failed = checks.iter().filter(|c| c.level == Level::Fail).count();
    if failed > 0 {
        bail!("{failed} problem(s) to fix before agents can run");
    }
    Ok(())
}

/// Write `.switchboard.toml` from what the repository looks like, then run
/// the checks.
pub fn init(home: &Path, force: bool) -> Result<()> {
    let repo = paths::main_checkout()?;
    let path = Config::path(&repo);
    if path.exists() && !force {
        println!(
            "{} already exists; keeping it (--force rewrites it)\n",
            config::FILE
        );
    } else {
        let c = detect(&repo);
        fs::write(&path, c.render())?;
        println!("wrote {}", path.display());
        println!(
            "  base:  {}",
            c.base.as_deref().unwrap_or("(current branch)")
        );
        println!(
            "  test:  {}",
            c.test
                .as_deref()
                .unwrap_or("(none found; set `test` to gate landing)")
        );
        println!("  setup: {}", c.setup.as_deref().unwrap_or("(none needed)"));
        println!("Commit it so everyone running agents here shares these settings.\n");
    }
    doctor(home)?;
    println!(
        "\nReady. Next:\n  switchboard task add \"describe a change\"\n  switchboard spawn 1\n  switchboard ui     # watch it in the dashboard"
    );
    Ok(())
}

/// Settings inferred from the files in `repo`.
fn detect(repo: &Path) -> Config {
    let has = |f: &str| repo.join(f).exists();
    let base = paths::git(Some(repo), &["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|b| b != "HEAD");
    let npm_test = fs::read_to_string(repo.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|p| p["scripts"]["test"].as_str().map(str::to_owned))
        .filter(|t| !t.contains("no test specified"));
    let test = if has("Cargo.toml") {
        Some("cargo test".to_owned())
    } else if npm_test.is_some() {
        Some(
            if has("pnpm-lock.yaml") {
                "pnpm test"
            } else if has("yarn.lock") {
                "yarn test"
            } else {
                "npm test"
            }
            .to_owned(),
        )
    } else if has("uv.lock") {
        Some("uv run pytest".to_owned())
    } else if has("pyproject.toml") || has("pytest.ini") || has("setup.py") {
        Some("pytest".to_owned())
    } else if has("go.mod") {
        Some("go test ./...".to_owned())
    } else if fs::read_to_string(repo.join("Makefile"))
        .is_ok_and(|m| m.lines().any(|l| l.starts_with("test:")))
    {
        Some("make test".to_owned())
    } else if fs::read_dir(repo.join("tests")).is_ok_and(|d| {
        d.flatten().any(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with("test_") && n.ends_with(".py")
        })
    }) {
        // Python with no packaging: the standard library's runner.
        Some("python3 -m unittest discover -s tests -q".to_owned())
    } else {
        None
    };
    // node_modules is cloned into new worktrees, so Node needs no setup.
    let setup = has("uv.lock").then(|| "uv sync".to_owned());
    Config {
        base,
        setup,
        test,
        ..Config::default()
    }
}

/// Which models agents and plan will use, and why.
fn models(c: &Config) -> Check {
    let (agents, from) = crate::harness::effective_model(c.model.as_deref());
    let (plan, plan_from) = crate::harness::effective_model(c.plan_model.as_deref());
    let detail = if (&agents, from) == (&plan, plan_from) {
        format!("{agents} for agents and plan ({from})")
    } else {
        format!("agents: {agents} ({from}); plan: {plan} ({plan_from})")
    };
    Check::ok("model", detail)
}

fn checks(home: &Path) -> Vec<Check> {
    let mut out = Vec::new();
    match paths::main_checkout() {
        Ok(repo) => out.push(Check::ok("git repository", repo.display().to_string())),
        Err(_) => {
            out.push(Check::fail(
                "git repository",
                "not inside one",
                "cd into your project (or git init)",
            ));
            return out;
        }
    }
    out.push(git_version());
    out.push(match Config::current() {
        Ok(c) if Config::path(&paths::main_checkout().unwrap_or_default()).exists() => Check::ok(
            "config",
            format!(
                "{}; test: {}",
                config::FILE,
                c.test.as_deref().unwrap_or("none")
            ),
        ),
        Ok(_) => Check::warn(
            "config",
            format!("no {}; using defaults", config::FILE),
            "switchboard init",
        ),
        Err(e) => Check::fail("config", format!("{e:#}"), format!("fix {}", config::FILE)),
    });
    out.push(models(&Config::current().unwrap_or_default()));
    out.extend(claude());
    out.push(gh());
    out.push(
        match Client::connect(home, switchboard_core::HUMAN)
            .and_then(|mut c| c.call("status", Value::Null))
        {
            Ok(_) => Check::ok("daemon", format!("running; state in {}", home.display())),
            Err(e) => Check::fail(
                "daemon",
                format!("{e:#}"),
                format!("see {}", home.join("switchboard.log").display()),
            ),
        },
    );
    out
}

fn git_version() -> Check {
    let v = paths::git(None, &["--version"]).unwrap_or_default();
    let ver: Vec<u32> = v
        .split_whitespace()
        .nth(2)
        .unwrap_or("0")
        .split('.')
        .take(2)
        .map(|n| n.parse().unwrap_or(0))
        .collect();
    let new_enough = ver.as_slice() >= [2, 38].as_slice();
    if new_enough {
        Check::ok("git", v)
    } else {
        Check::warn(
            "git",
            format!("{v}: early conflict detection needs 2.38+"),
            "upgrade git",
        )
    }
}

fn claude() -> Vec<Check> {
    let bin = std::env::var("SWITCHBOARD_CLAUDE_BIN").unwrap_or_else(|_| "claude".into());
    let version = Command::new(&bin)
        .arg("--version")
        .stderr(Stdio::null())
        .output();
    let Ok(v) = version
        .as_ref()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    else {
        return vec![Check::fail(
            "Claude Code",
            format!("`{bin}` not found"),
            "install it: https://claude.com/claude-code",
        )];
    };
    let mut out = vec![
        Check::ok("Claude Code", v),
        plugin(&bin),
        shared_cache(&bin),
    ];
    if std::env::var_os("ANTHROPIC_API_KEY").is_some() {
        out.push(Check::ok("Claude login", "ANTHROPIC_API_KEY is set"));
        return out;
    }
    out.push(match crate::account::status() {
        Some(s) if s["loggedIn"] == true => {
            let plan = crate::account::Plan::from_status(&s);
            Check::ok(
                "Claude login",
                format!(
                    "logged in ({}, {}): {} agents at once unless max_agents is set",
                    s["authMethod"].as_str().unwrap_or("unknown method"),
                    plan.name(),
                    plan.default_max_agents()
                ),
            )
        }
        Some(_) => Check::fail("Claude login", "not logged in", "claude auth login"),
        // Older Claude Code without `auth status`: cannot tell, so do not block.
        None => Check::warn(
            "Claude login",
            "could not check",
            "make sure `claude` starts without asking you to log in",
        ),
    });
    out
}

/// Whether this Claude Code can share agents' prompt cache across worktrees.
fn shared_cache(bin: &str) -> Check {
    if std::env::var("SWITCHBOARD_SHARED_CACHE").is_ok_and(|v| v == "0") {
        return Check::ok("prompt cache", "sharing off (SWITCHBOARD_SHARED_CACHE=0)");
    }
    let help = Command::new(bin)
        .arg("--help")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    if help.contains(crate::harness::SHARED_CACHE_FLAG) {
        Check::ok("prompt cache", "shared across agents' worktrees")
    } else {
        Check::fail(
            "prompt cache",
            format!(
                "this Claude Code has no {}",
                crate::harness::SHARED_CACHE_FLAG
            ),
            "claude update, or set SWITCHBOARD_SHARED_CACHE=0",
        )
    }
}

/// Optional: without the plugin, only spawned agents join; the human's own
/// sessions do not.
fn plugin(bin: &str) -> Check {
    let installed = Command::new(bin)
        .args(["plugin", "list", "--json"])
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
        .and_then(|l| {
            l.as_array()?.iter().find_map(|p| {
                let id = p["id"].as_str()?;
                id.starts_with("switchboard@").then(|| p["enabled"] == true)
            })
        });
    match installed {
        Some(true) => Check::ok("plugin", "your Claude sessions here join as `lead`"),
        Some(false) => Check::warn(
            "plugin",
            "installed but disabled",
            "claude plugin enable switchboard",
        ),
        None => Check::warn(
            "plugin",
            "not installed: only spawned agents join, not your own sessions",
            "claude plugin marketplace add somlunavat/switchboard && claude plugin install switchboard@switchboard",
        ),
    }
}

fn gh() -> Check {
    let has_remote = paths::git(None, &["remote"]).is_ok_and(|r| !r.is_empty());
    if !has_remote {
        return Check::ok("delivery", "no git remote: agents commit locally");
    }
    let installed = Command::new("gh")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !installed {
        return Check::warn(
            "delivery",
            "gh not installed: agents push branches, you open PRs",
            "install gh: https://cli.github.com",
        );
    }
    let authed = Command::new("gh")
        .args(["auth", "token"])
        .output()
        .is_ok_and(|o| o.status.success());
    if authed {
        Check::ok("delivery", "agents open pull requests with gh")
    } else {
        Check::warn(
            "delivery",
            "gh not logged in: agents push branches, you open PRs",
            "gh auth login",
        )
    }
}

fn print(checks: &[Check]) {
    use std::io::IsTerminal;
    let color = std::io::stdout().is_terminal();
    for c in checks {
        let (mark, code) = match c.level {
            Level::Ok => ("✓", "32"),
            Level::Warn => ("!", "33"),
            Level::Fail => ("✗", "31"),
        };
        let mark = if color {
            format!("\x1b[{code}m{mark}\x1b[0m")
        } else {
            mark.to_owned()
        };
        println!("{mark} {:<15} {}", c.name, c.detail);
        if let Some(fix) = &c.fix {
            println!("  {:<15} fix: {fix}", "");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(files: &[(&str, &str)]) -> std::path::PathBuf {
        let d =
            std::env::temp_dir().join(format!("sb-detect-{}-{}", std::process::id(), files.len()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        for (f, body) in files {
            let path = d.join(f);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        d
    }

    #[test]
    fn detects_test_and_setup_commands() {
        type Case<'a> = (&'a [(&'a str, &'a str)], Option<&'a str>, Option<&'a str>);
        let cases: &[Case] = &[
            (&[("Cargo.toml", "")], Some("cargo test"), None),
            (
                &[
                    ("package.json", r#"{"scripts":{"test":"vitest run"}}"#),
                    ("pnpm-lock.yaml", ""),
                ],
                Some("pnpm test"),
                None,
            ),
            (
                &[(
                    "package.json",
                    r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
                )],
                None,
                None,
            ),
            (
                &[("pyproject.toml", ""), ("uv.lock", "")],
                Some("uv run pytest"),
                Some("uv sync"),
            ),
            (
                &[("tests/test_slug.py", ""), ("README.md", "")],
                Some("python3 -m unittest discover -s tests -q"),
                None,
            ),
            (&[("tests/fixture.txt", "")], None, None),
        ];
        for (files, test, setup) in cases {
            let d = repo(files);
            let c = detect(&d);
            assert_eq!(c.test.as_deref(), *test, "{files:?}");
            assert_eq!(c.setup.as_deref(), *setup, "{files:?}");
            let _ = fs::remove_dir_all(d);
        }
    }
}
