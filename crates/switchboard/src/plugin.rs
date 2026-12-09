//! The Claude Code plugin (`plugin/` in the repository): its hooks and MCP
//! server run in every session, so they decide here whether a session joins.
//!
//! A session joins when its repository has a `.switchboard.toml` and nothing
//! else already wires switchboard in: spawned agents get hooks and the MCP
//! server from `spawn`, and `install-hooks` writes project hooks. Without
//! these checks every hook would run twice.

use std::env;

use crate::config::Config;
use crate::{harness, paths};

/// Identity of a session the human runs themselves.
pub const LEAD: &str = "lead";

/// The identity the session in the current directory joins as, or `None`
/// if the plugin stays out of it.
pub fn identity() -> Option<String> {
    if env::var_os("SWITCHBOARD_WORKTREE").is_some_and(|w| !w.is_empty()) {
        return None;
    }
    let repo = paths::main_checkout().ok()?;
    let dir = paths::git(None, &["rev-parse", "--show-toplevel"]).ok()?;
    if !Config::path(&repo).exists() || harness::hooks_installed(dir.as_ref()) {
        return None;
    }
    Some(
        env::var("SWITCHBOARD_AGENT")
            .ok()
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| LEAD.to_owned()),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    /// The plugin's hooks.json must register the same events, matchers and
    /// timeouts as the hooks spawn writes, with `--plugin` added.
    #[test]
    fn plugin_hooks_match_spawned_hooks() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugin/hooks/hooks.json");
        let file: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut want = json!({});
        for (event, matcher, arg, timeout) in crate::harness::HOOK_EVENTS {
            let mut hook =
                json!({ "type": "command", "command": format!("switchboard hook {arg} --plugin") });
            if let Some(t) = timeout {
                hook["timeout"] = json!(t);
            }
            let mut entry = json!({ "hooks": [hook] });
            if let Some(m) = matcher {
                entry["matcher"] = json!(m);
            }
            want[*event] = json!([entry]);
        }
        assert_eq!(file["hooks"], want);
    }
}
