//! Where switchboard keeps its state.
//!
//! By default that is `<git-common-dir>/switchboard/`: every worktree of a
//! repository shares it (so one daemon serves all agents of a project), and
//! git never tracks it. `SWITCHBOARD_HOME` overrides it.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

pub fn home() -> Result<PathBuf> {
    if let Some(h) = env::var_os("SWITCHBOARD_HOME").filter(|h| !h.is_empty()) {
        return Ok(PathBuf::from(h));
    }
    Ok(git_common_dir()?.join("switchboard"))
}

pub fn git_common_dir() -> Result<PathBuf> {
    git(None, &["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .map(PathBuf::from)
        .context("switchboard keeps its state in the repository's git directory; run it inside a git repository or set SWITCHBOARD_HOME")
}

/// Run git and return trimmed stdout, or its stderr as the error.
pub fn git(dir: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    let out = cmd.args(args).output().context("failed to run git")?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

/// The daemon's socket. Unix socket paths are limited to ~108 bytes, so deep
/// state directories fall back to a hashed name in the runtime directory.
pub fn socket(home: &Path) -> PathBuf {
    let p = home.join("switchboard.sock");
    if p.as_os_str().len() < 100 {
        return p;
    }
    let dir = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    dir.join(format!(
        "switchboard-{:016x}.sock",
        fnv1a(home.as_os_str().as_encoded_bytes())
    ))
}

/// Agent worktrees live beside the main checkout: `<repo>.worktrees/<agent>`.
/// The repository's main checkout (where `.git` lives), even when run from
/// an agent's worktree.
pub fn main_checkout() -> Result<PathBuf> {
    let common = git_common_dir()?;
    Ok(if common.file_name().is_some_and(|n| n == ".git") {
        common.parent().unwrap_or(&common).to_path_buf()
    } else {
        common
    })
}

pub fn worktree_root() -> Result<PathBuf> {
    if let Some(r) = env::var_os("SWITCHBOARD_WORKTREES").filter(|r| !r.is_empty()) {
        return Ok(PathBuf::from(r));
    }
    let main = main_checkout()?;
    let name = main
        .file_name()
        .map_or_else(|| "repo".into(), |n| n.to_string_lossy().into_owned());
    Ok(main.with_file_name(format!("{name}.worktrees")))
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}
