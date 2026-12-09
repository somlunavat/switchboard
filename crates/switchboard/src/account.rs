//! Which Claude plan agents run on, from `claude auth status`. On a
//! subscription the plan's usage window is the scarce thing, so it sets how
//! many agents run at once unless the project says otherwise.

use std::process::{Command, Stdio};

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    Pro,
    Max,
    Ultra,
    Team,
    Enterprise,
    /// An API key: billed per token, no usage window.
    Api,
    Unknown,
}

impl Plan {
    /// Agents to run at once when `max_agents` is not set. Each agent draws
    /// on the same usage window, so smaller plans run fewer, and an agent
    /// that would only hit the limit early is not started.
    pub fn default_max_agents(self) -> usize {
        match self {
            Self::Pro => 2,
            Self::Max | Self::Team | Self::Enterprise => 3,
            Self::Ultra => 5,
            Self::Api | Self::Unknown => 4,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Pro => "Pro",
            Self::Max => "Max",
            Self::Ultra => "Ultra",
            Self::Team => "Team",
            Self::Enterprise => "Enterprise",
            Self::Api => "API key",
            Self::Unknown => "unknown plan",
        }
    }

    fn from_name(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "pro" => Self::Pro,
            "max" | "max_5x" | "max5x" => Self::Max,
            // Max 20x was renamed Ultra.
            "ultra" | "max_20x" | "max20x" => Self::Ultra,
            "team" => Self::Team,
            "enterprise" => Self::Enterprise,
            "api" => Self::Api,
            _ => Self::Unknown,
        }
    }

    /// The plan in `claude auth status` JSON.
    pub fn from_status(status: &Value) -> Self {
        if status["authMethod"] != "claude.ai" {
            return if status["loggedIn"] == true {
                Self::Api
            } else {
                Self::Unknown
            };
        }
        status["subscriptionType"]
            .as_str()
            .or_else(|| status["planTier"].as_str())
            .map_or(Self::Unknown, Self::from_name)
    }
}

/// The plan agents will run on, looked up once per process.
/// `SWITCHBOARD_PLAN` overrides detection.
pub fn plan() -> Plan {
    static PLAN: std::sync::OnceLock<Plan> = std::sync::OnceLock::new();
    *PLAN.get_or_init(detect)
}

fn detect() -> Plan {
    if let Ok(p) = std::env::var("SWITCHBOARD_PLAN") {
        return Plan::from_name(&p);
    }
    if std::env::var_os("ANTHROPIC_API_KEY").is_some() {
        return Plan::Api;
    }
    status().map_or(Plan::Unknown, |s| Plan::from_status(&s))
}

/// `claude auth status`, or None if it cannot be run or read.
pub fn status() -> Option<Value> {
    let bin = std::env::var("SWITCHBOARD_CLAUDE_BIN").unwrap_or_else(|_| "claude".into());
    let out = Command::new(bin)
        .args(["auth", "status"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    serde_json::from_slice(&out.stdout).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plans_from_auth_status() {
        let sub =
            |t: &str| json!({"loggedIn": true, "authMethod": "claude.ai", "subscriptionType": t});
        assert_eq!(Plan::from_status(&sub("pro")), Plan::Pro);
        assert_eq!(Plan::from_status(&sub("max")), Plan::Max);
        assert_eq!(Plan::from_status(&sub("max_20x")), Plan::Ultra);
        assert_eq!(Plan::from_status(&sub("something new")), Plan::Unknown);
        let tier_only = json!({"loggedIn": true, "authMethod": "claude.ai", "planTier": "ultra"});
        assert_eq!(Plan::from_status(&tier_only), Plan::Ultra);
        let console = json!({"loggedIn": true, "authMethod": "console"});
        assert_eq!(Plan::from_status(&console), Plan::Api);
        assert_eq!(
            Plan::from_status(&json!({"loggedIn": false})),
            Plan::Unknown
        );
        assert_eq!(Plan::Pro.default_max_agents(), 2);
        assert_eq!(Plan::Max.default_max_agents(), 3);
    }
}
