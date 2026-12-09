//! Early conflict detection: find agents whose work will collide while they
//! can still talk it over, not when the second pull request fails to merge.
//!
//! For each pair of agents with a worktree:
//! - committed work is merged in memory with `git merge-tree --write-tree`
//!   (git 2.38+), which names the files that would conflict;
//! - uncommitted work overlaps when one agent has a file modified in its
//!   worktree that the other has also changed, committed or not.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use switchboard_core::model::{Kind, SendArgs};

/// An agent's work, as far as git can see it.
pub struct Work {
    pub agent: String,
    pub branch: String,
    pub worktree: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Finding {
    pub a: String,
    pub b: String,
    /// Files whose committed changes would conflict on merge.
    pub conflicts: Vec<String>,
    /// Files changed by both where at least one change is uncommitted.
    pub overlaps: Vec<String>,
}

/// Check every pair in `work`. `shared` files (lockfiles and the like) are
/// expected to overlap, so only real conflicts in them are reported.
pub fn scan(repo: &Path, work: &[Work], shared: impl Fn(&str) -> bool) -> Vec<Finding> {
    let dirty: Vec<BTreeSet<String>> = work.iter().map(|w| uncommitted(&w.worktree)).collect();
    let mut out = Vec::new();
    for i in 0..work.len() {
        for j in i + 1..work.len() {
            let (a, b) = (&work[i], &work[j]);
            let conflicts = merge_conflicts(repo, &a.branch, &b.branch);
            let committed_a = changed_since_fork(repo, &b.branch, &a.branch);
            let committed_b = changed_since_fork(repo, &a.branch, &b.branch);
            let touched = |dirty: &BTreeSet<String>, committed: &BTreeSet<String>, f: &String| {
                dirty.contains(f) || committed.contains(f)
            };
            let overlaps: Vec<String> = dirty[i]
                .iter()
                .filter(|f| touched(&dirty[j], &committed_b, f))
                .chain(dirty[j].iter().filter(|f| committed_a.contains(*f)))
                .filter(|f| !shared(f) && !conflicts.contains(f))
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if !conflicts.is_empty() || !overlaps.is_empty() {
                out.push(Finding {
                    a: a.agent.clone(),
                    b: b.agent.clone(),
                    conflicts,
                    overlaps,
                });
            }
        }
    }
    out
}

impl Finding {
    /// The messages to send: one to each agent, written as from the other
    /// so a reply reaches the agent to settle it with, and one to the human
    /// for conflicts in committed work. Idempotency keys make each finding
    /// be reported once, across daemon restarts too.
    pub fn messages(&self) -> Vec<(String, SendArgs)> {
        let key = |to: &str| {
            format!(
                "conflict:{}:{}:{to}:{:016x}",
                self.a,
                self.b,
                fnv1a(&format!("{:?}{:?}", self.conflicts, self.overlaps))
            )
        };
        let files = |list: &[String]| {
            let mut s = list
                .iter()
                .take(10)
                .map(|f| format!("`{f}`"))
                .collect::<Vec<_>>()
                .join(", ");
            if list.len() > 10 {
                s.push_str(&format!(" and {} more", list.len() - 10));
            }
            s
        };
        let mut detail = Vec::new();
        if !self.conflicts.is_empty() {
            detail.push(format!(
                "Committed changes will conflict on merge in {}.",
                files(&self.conflicts)
            ));
        }
        if !self.overlaps.is_empty() {
            detail.push(format!(
                "You are both changing {} (not yet committed).",
                files(&self.overlaps)
            ));
        }
        let detail = detail.join(" ");
        let to_agent = |to: &str, other: &str| SendArgs {
            to: to.to_owned(),
            subject: format!("switchboard: your work overlaps with {other}'s"),
            body: format!(
                "{detail} Detected by switchboard; this message comes from {other} so that \
                 replying reaches them. Agree who changes what before going further."
            ),
            kind: Kind::Info,
            idempotency_key: Some(key(to)),
            ..Default::default()
        };
        let mut out = vec![
            (self.b.clone(), to_agent(&self.a, &self.b)),
            (self.a.clone(), to_agent(&self.b, &self.a)),
        ];
        if !self.conflicts.is_empty() {
            out.push((
                self.a.clone(),
                SendArgs {
                    to: switchboard_core::HUMAN.to_owned(),
                    subject: format!("{} and {} will conflict", self.a, self.b),
                    body: format!("{detail} Both agents have been told."),
                    kind: Kind::Blocked,
                    idempotency_key: Some(key(switchboard_core::HUMAN)),
                    ..Default::default()
                },
            ));
        }
        out
    }
}

/// Files `git merge-tree` reports as conflicting when merging `a` and `b`.
/// Empty when they merge cleanly, or when git is too old to tell.
fn merge_conflicts(repo: &Path, a: &str, b: &str) -> Vec<String> {
    let Ok(out) = Command::new("git")
        .current_dir(repo)
        .args([
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            a,
            b,
        ])
        .output()
    else {
        return Vec::new();
    };
    // Exit 1 means conflicts: the tree id, then one conflicted file per line.
    if out.status.code() != Some(1) {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip(1)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Files `branch` changed since it forked from `other`.
fn changed_since_fork(repo: &Path, other: &str, branch: &str) -> BTreeSet<String> {
    lines(
        repo,
        &["diff", "--name-only", &format!("{other}...{branch}")],
    )
}

/// Files modified, staged or added in `worktree` and not yet committed.
fn uncommitted(worktree: &Path) -> BTreeSet<String> {
    let mut files = lines(worktree, &["diff", "--name-only", "HEAD"]);
    files.extend(lines(
        worktree,
        &["ls-files", "--others", "--exclude-standard"],
    ));
    files
}

fn lines(dir: &Path, args: &[&str]) -> BTreeSet<String> {
    crate::paths::git(Some(dir), args)
        .map(|s| {
            s.lines()
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn fnv1a(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn finds_conflicts_and_overlaps_between_agents() {
        let base = std::env::temp_dir().join(format!("sb-conflicts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        for f in ["a.rs", "b.rs", "c.rs", "Cargo.lock"] {
            fs::write(repo.join(f), "one\ntwo\nthree\n").unwrap();
        }
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        let work: Vec<Work> = ["x", "y", "z"]
            .iter()
            .map(|n| {
                let wt = base.join(n);
                git(
                    &repo,
                    &["worktree", "add", "-q", "-b", n, wt.to_str().unwrap()],
                );
                Work {
                    agent: format!("agent-{n}"),
                    branch: (*n).to_owned(),
                    worktree: wt,
                }
            })
            .collect();
        // x and y both commit different changes to the same line of a.rs.
        for (n, text) in [("x", "ONE\n"), ("y", "uno\n")] {
            let wt = base.join(n);
            fs::write(wt.join("a.rs"), format!("{text}two\nthree\n")).unwrap();
            git(&wt, &["commit", "-qam", "edit a"]);
        }
        // y has b.rs uncommitted, which x committed; both touch Cargo.lock.
        fs::write(base.join("x/b.rs"), "one\ntwo\nthree\nfour\n").unwrap();
        git(&base.join("x"), &["commit", "-qam", "edit b"]);
        fs::write(base.join("y/b.rs"), "zero\none\ntwo\nthree\n").unwrap();
        fs::write(base.join("x/Cargo.lock"), "x").unwrap();
        fs::write(base.join("y/Cargo.lock"), "y").unwrap();
        // z works alone, on an untracked new file.
        fs::write(base.join("z/new.rs"), "").unwrap();

        let found = scan(&repo, &work, |f| f == "Cargo.lock");
        assert_eq!(
            found,
            [Finding {
                a: "agent-x".into(),
                b: "agent-y".into(),
                conflicts: vec!["a.rs".into()],
                overlaps: vec!["b.rs".into()],
            }]
        );
        let msgs = found[0].messages();
        assert_eq!(msgs.len(), 3, "both agents and the human");
        assert_eq!(
            (msgs[0].0.as_str(), msgs[0].1.to.as_str()),
            ("agent-y", "agent-x")
        );
        assert!(
            msgs[0].1.body.contains("conflict on merge in `a.rs`"),
            "{}",
            msgs[0].1.body
        );
        assert!(msgs[0].1.body.contains("changing `b.rs`"));
        assert_eq!(msgs[2].1.to, "human");
        // The same finding always produces the same keys.
        assert_eq!(
            found[0].messages()[1].1.idempotency_key,
            msgs[1].1.idempotency_key
        );
        let _ = fs::remove_dir_all(&base);
    }
}
