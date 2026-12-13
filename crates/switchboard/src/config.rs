//! `.switchboard.toml`: project settings committed with the repository, so
//! everyone who runs agents on it gets the same behaviour. Every field is
//! optional; a missing file means defaults.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const FILE: &str = ".switchboard.toml";

/// Files agents commonly all need to touch. Locking them on first edit
/// would serialize every agent behind one, so they are never auto-locked.
/// As in .gitignore, a pattern without a `/` matches a file name at any
/// depth.
pub const DEFAULT_SHARED: &[&str] = &[
    "package.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "Cargo.toml",
    "Cargo.lock",
    "pyproject.toml",
    "uv.lock",
    "poetry.lock",
    "go.mod",
    "go.sum",
    "CHANGELOG.md",
    "README.md",
];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Branch agents start from and work lands on. Default: the branch
    /// checked out in the main worktree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Command run in a new worktree before its agent starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup: Option<String>,
    /// Command that must pass before work lands; agents are told to run it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
    /// Most agents the scheduler runs at once. Default: by Claude plan
    /// (see `account::Plan::default_max_agents`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_agents: Option<usize>,
    /// Bash output longer than this many lines reaches agents cut to its
    /// start and end. Default 200; 0 keeps everything.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_lines: Option<usize>,
    /// Claude model for agents, as `--model` takes it ("sonnet", "opus" or
    /// a full name). Default: the user's Claude Code setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Claude model for `switchboard plan`. Default: the user's setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_model: Option<String>,
    pub locks: Locks,
    pub budget: Budget,
    pub resources: Resources,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Resources {
    /// Memory, in MB, everything one agent runs may use together; past it
    /// the biggest of its processes (never the agent itself) is stopped.
    /// Default: no limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_memory_mb: Option<u64>,
    /// No new agent starts while less memory than this, in MB, is
    /// available. Default 1024; 0 turns the check off, except under
    /// critical memory pressure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_free_mb: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Locks {
    /// Path globs never locked automatically on edit.
    pub shared: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Budget {
    /// Spend after which an agent is no longer resumed, in USD at API
    /// prices (on a subscription, an estimate rather than a charge).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_agent_usd: Option<f64>,
    /// Tokens processed, cache reads included, after which an agent is no
    /// longer resumed. The natural cap on a subscription.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_agent_tokens: Option<u64>,
}

impl Default for Locks {
    fn default() -> Self {
        Self {
            shared: DEFAULT_SHARED.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

impl Config {
    pub fn path(repo: &Path) -> PathBuf {
        repo.join(FILE)
    }

    /// The repository's config, or defaults when it has none.
    pub fn load(repo: &Path) -> Result<Self> {
        let path = Self::path(repo);
        match fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("invalid {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("could not read {}", path.display())),
        }
    }

    /// The config of the repository the current directory is in.
    pub fn current() -> Result<Self> {
        Self::load(&crate::paths::main_checkout()?)
    }

    /// The line limit on Bash output agents see; 0 means none.
    pub fn max_output_lines(&self) -> usize {
        self.max_output_lines.unwrap_or(200)
    }

    /// Most agents to run at once: `max_agents`, else the plan's default.
    pub fn max_agents(&self) -> usize {
        self.max_agents
            .unwrap_or_else(|| crate::account::plan().default_max_agents())
    }

    /// The branch work starts from and lands on: `base`, else the branch
    /// checked out in the main worktree.
    pub fn base_branch(&self) -> Result<String> {
        if let Some(b) = &self.base {
            return Ok(b.clone());
        }
        let main = crate::paths::main_checkout()?;
        let b = crate::paths::git(Some(&main), &["rev-parse", "--abbrev-ref", "HEAD"])?;
        anyhow::ensure!(
            b != "HEAD",
            "the main worktree has no branch checked out; set `base`"
        );
        Ok(b)
    }

    /// Whether `path` (relative to the repository root) is on the shared
    /// list, and so never locked automatically.
    pub fn is_shared(&self, path: &str) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path);
        self.locks.shared.iter().any(|p| {
            let p = p.trim_start_matches("./");
            if p.contains('/') {
                switchboard_core::glob::matches(p, path)
            } else {
                switchboard_core::glob::matches(p, name)
            }
        })
    }

    pub fn parse(text: &str) -> Result<Self> {
        let c: Self = toml::from_str(text)?;
        anyhow::ensure!(c.max_agents != Some(0), "max_agents must be at least 1");
        anyhow::ensure!(
            c.max_output_lines.is_none_or(|n| n == 0 || n >= 50),
            "max_output_lines must be 0 (no limit) or at least 50"
        );
        for (key, m) in [("model", &c.model), ("plan_model", &c.plan_model)] {
            anyhow::ensure!(
                m.as_deref()
                    .is_none_or(|m| !m.trim().is_empty() && !m.contains(char::is_whitespace)),
                "{key} must be a model name such as \"sonnet\""
            );
        }
        if let Some(b) = c.budget.per_agent_usd {
            anyhow::ensure!(b > 0.0, "budget.per_agent_usd must be positive");
        }
        if let Some(t) = c.budget.per_agent_tokens {
            anyhow::ensure!(t > 0, "budget.per_agent_tokens must be positive");
        }
        if let Some(m) = c.resources.agent_memory_mb {
            anyhow::ensure!(m > 0, "resources.agent_memory_mb must be positive");
        }
        Ok(c)
    }

    /// The file `init` writes: every setting, commented where unset.
    pub fn render(&self) -> String {
        let opt = |key: &str, v: &Option<String>, hint: &str| match v {
            Some(v) => format!("{key} = {}\n", quote(v)),
            None => format!("# {key} = {}\n", quote(hint)),
        };
        let mut s = String::from(
            "# switchboard project settings: https://github.com/somlunavat/switchboard\n\n",
        );
        s.push_str("# Branch agents start from and work lands on.\n");
        s.push_str(&opt("base", &self.base, "main"));
        s.push_str("# Run in each new agent worktree before the agent starts.\n");
        s.push_str(&opt("setup", &self.setup, "npm ci"));
        s.push_str("# Must pass before work lands; agents run it before they finish.\n");
        s.push_str(&opt("test", &self.test, "npm test"));
        s.push_str(
            "# Most agents running at once. Default: by Claude plan (Pro 2, Max 3, Ultra 5).\n",
        );
        match self.max_agents {
            Some(n) => s.push_str(&format!("max_agents = {n}\n\n")),
            None => s.push_str("# max_agents = 3\n\n"),
        }
        s.push_str("# Long command output reaches agents cut to its start and end (0: never).\n");
        match self.max_output_lines {
            Some(n) => s.push_str(&format!("max_output_lines = {n}\n\n")),
            None => s.push_str("# max_output_lines = 200\n\n"),
        }
        s.push_str(
            "# Claude model for agents and for `switchboard plan`, as --model takes it.\n\
             # Default: your Claude Code setting. `spawn <task> -- --model …` overrides it.\n",
        );
        s.push_str(&opt("model", &self.model, "sonnet"));
        s.push_str(&opt("plan_model", &self.plan_model, "opus"));
        s.push('\n');
        s.push_str("[locks]\n# Never locked automatically when an agent edits them.\nshared = [\n");
        for g in &self.locks.shared {
            s.push_str(&format!("  {},\n", quote(g)));
        }
        s.push_str(
            "]\n\n[budget]\n# Stop resuming an agent once it has processed this many tokens\n\
             # (cache reads included), or spent this much at API prices.\n",
        );
        match self.budget.per_agent_tokens {
            Some(t) => s.push_str(&format!("per_agent_tokens = {t}\n")),
            None => s.push_str("# per_agent_tokens = 5000000\n"),
        }
        match self.budget.per_agent_usd {
            Some(b) => s.push_str(&format!("per_agent_usd = {b}\n")),
            None => s.push_str("# per_agent_usd = 5.0\n"),
        }
        s.push_str(
            "\n[resources]\n# Memory in MB everything one agent runs may use together; past it the\n\
             # biggest of its processes is stopped and the agent told. Default: no limit.\n",
        );
        match self.resources.agent_memory_mb {
            Some(m) => s.push_str(&format!("agent_memory_mb = {m}\n")),
            None => s.push_str("# agent_memory_mb = 4096\n"),
        }
        s.push_str("# No new agent starts while less memory than this (MB) is available.\n");
        match self.resources.min_free_mb {
            Some(m) => s.push_str(&format!("min_free_mb = {m}\n")),
            None => s.push_str(&format!(
                "# min_free_mb = {}\n",
                crate::resources::DEFAULT_MIN_FREE_MB
            )),
        }
        s
    }

    /// Available memory, in MB, below which no new agent starts.
    pub fn min_free_mb(&self) -> u64 {
        self.resources
            .min_free_mb
            .unwrap_or(crate::resources::DEFAULT_MIN_FREE_MB)
    }
}

fn quote(s: &str) -> String {
    toml::Value::String(s.to_owned()).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fields_take_defaults() {
        let c = Config::parse("test = \"cargo test\"").unwrap();
        assert_eq!(c.test.as_deref(), Some("cargo test"));
        assert_eq!(c.max_agents, None);
        assert!(c.locks.shared.contains(&"Cargo.lock".to_owned()));
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn shared_patterns_match_like_gitignore() {
        let c = Config {
            locks: Locks {
                shared: vec!["package.json".into(), "docs/**".into(), "*.lock".into()],
            },
            ..Config::default()
        };
        assert!(c.is_shared("package.json"));
        assert!(
            c.is_shared("apps/web/package.json"),
            "bare names match at any depth"
        );
        assert!(c.is_shared("docs/guide/intro.md"));
        assert!(
            !c.is_shared("src/docs/intro.md"),
            "patterns with a slash are anchored"
        );
        assert!(c.is_shared("Cargo.lock"));
        assert!(!c.is_shared("src/main.rs"));
        assert!(Config::default().is_shared("crates/core/Cargo.toml"));
    }

    #[test]
    fn rejects_typos_and_bad_values() {
        assert!(Config::parse("max_agent = 3").is_err(), "unknown key");
        assert!(Config::parse("max_agents = 0").is_err());
        assert!(Config::parse("[budget]\nper_agent_usd = -1").is_err());
        assert!(Config::parse("[resources]\nagent_memory_mb = 0").is_err());
        assert!(Config::parse("model = \"\"").is_err());
        assert!(Config::parse("plan_model = \"claude opus\"").is_err());
    }

    #[test]
    fn rendered_file_round_trips() {
        let c = Config {
            base: Some("main".into()),
            test: Some("npm test".into()),
            model: Some("sonnet".into()),
            plan_model: Some("claude-opus-5-5".into()),
            budget: Budget {
                per_agent_usd: Some(2.5),
                per_agent_tokens: Some(2_000_000),
            },
            resources: Resources {
                agent_memory_mb: Some(4096),
                min_free_mb: Some(0),
            },
            ..Config::default()
        };
        assert_eq!(Config::parse(&c.render()).unwrap(), c);
        let defaults = Config::default().render();
        assert!(defaults.contains("# setup = \"npm ci\""), "{defaults}");
        assert_eq!(Config::parse(&defaults).unwrap(), Config::default());
    }
}
