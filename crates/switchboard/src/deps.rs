//! Give a new worktree the main checkout's installed dependencies, so an
//! agent can run tests without reinstalling first.
//!
//! Only gitignored directories with no tracked files are shared, and only
//! by copy-on-write clone (APFS clonefile, or reflink on Linux): an agent
//! that reinstalls or patches its copy never touches the main checkout.
//! Hardlinks would. Virtualenvs are left out on purpose: they hardcode
//! absolute paths, and editable installs would point the agent's tests at
//! the main checkout's source.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::paths;

/// Dependency directories that are safe to relocate.
const SHARED: &[&str] = &["node_modules"];

/// What happened to each dependency directory the main checkout has.
#[derive(Debug, PartialEq, Eq)]
pub enum Shared {
    Cloned(&'static str),
    /// The filesystem cannot clone; the agent installs its own.
    Unsupported(&'static str),
}

pub fn share(main: &Path, worktree: &Path) -> Vec<Shared> {
    SHARED
        .iter()
        .filter(|name| {
            main.join(name).is_dir()
                && !worktree.join(name).exists()
                && ignored_and_untracked(worktree, name)
        })
        .map(|&name| {
            if clone(&main.join(name), &worktree.join(name)) {
                Shared::Cloned(name)
            } else {
                Shared::Unsupported(name)
            }
        })
        .collect()
}

fn ignored_and_untracked(worktree: &Path, name: &str) -> bool {
    // The trailing slash matters: `node_modules/` patterns match directories
    // only, and the directory does not exist in the new worktree yet.
    paths::git(Some(worktree), &["check-ignore", "-q", &format!("{name}/")]).is_ok()
        && paths::git(Some(worktree), &["ls-files", "--", name]).is_ok_and(|o| o.is_empty())
}

/// Copy-on-write clone of a directory tree. Never falls back to a full copy
/// or hardlinks; a partial result is removed.
fn clone(src: &Path, dst: &Path) -> bool {
    let mut cp = Command::new("cp");
    if cfg!(target_os = "macos") {
        cp.arg("-cR");
    } else {
        cp.args(["-R", "--reflink=always"]);
    }
    let ok = cp
        .arg(src)
        .arg(dst)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        let _ = fs::remove_dir_all(dst);
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    }

    fn repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sb-deps-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| git(&dir, args);
        git(&["init", "-q"]);
        fs::write(dir.join(".gitignore"), "node_modules/\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        dir
    }

    #[test]
    fn clones_ignored_node_modules_copy_on_write() {
        let main = repo("main");
        let wt = main.with_extension("wt");
        let _ = fs::remove_dir_all(&wt);
        paths::git(
            Some(&main),
            &["worktree", "add", "-q", wt.to_str().unwrap()],
        )
        .unwrap();
        fs::create_dir_all(main.join("node_modules/left-pad")).unwrap();
        fs::write(main.join("node_modules/left-pad/index.js"), "v1").unwrap();

        match share(&main, &wt).as_slice() {
            [Shared::Cloned("node_modules")] => {
                let copy = wt.join("node_modules/left-pad/index.js");
                assert_eq!(fs::read_to_string(&copy).unwrap(), "v1");
                // Writing the agent's copy leaves the main checkout alone.
                fs::write(&copy, "v2").unwrap();
                assert_eq!(
                    fs::read_to_string(main.join("node_modules/left-pad/index.js")).unwrap(),
                    "v1"
                );
                // Already present: left alone.
                assert!(share(&main, &wt).is_empty());
            }
            [Shared::Unsupported("node_modules")] => {
                assert!(!wt.join("node_modules").exists(), "no partial copy");
            }
            other => panic!("unexpected {other:?}"),
        }
        let _ = fs::remove_dir_all(&main);
        let _ = fs::remove_dir_all(&wt);
    }

    #[test]
    fn never_shares_unignored_dirs() {
        let main = repo("unignored");
        fs::write(main.join(".gitignore"), "").unwrap();
        git(&main, &["commit", "-qam", "stop ignoring"]);
        fs::create_dir_all(main.join("node_modules")).unwrap();
        fs::write(main.join("node_modules/local.js"), "x").unwrap();
        let wt = main.with_extension("wt");
        let _ = fs::remove_dir_all(&wt);
        paths::git(
            Some(&main),
            &["worktree", "add", "-q", wt.to_str().unwrap()],
        )
        .unwrap();
        // Untracked but not ignored: it may be work in progress, not deps.
        assert!(share(&main, &wt).is_empty());
        assert!(!wt.join("node_modules").exists());
        let _ = fs::remove_dir_all(&main);
        let _ = fs::remove_dir_all(&wt);
    }
}
