//! Lease resources and the small glob dialect used for `path:` leases.
//!
//! Paths are relative to the repository root. `*` and `?` stay within one
//! path segment, `**` spans any number of segments. A pattern also covers
//! everything below a path it matches, so `path:src/store` leases the whole
//! directory.

use std::fmt;

use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resource {
    Path(String),
    Port(u16),
}

impl Resource {
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        if let Some(n) = s.strip_prefix("port:") {
            return n.parse().map(Self::Port).map_err(|_| {
                Error::Invalid(format!("`{s}` is not a valid port; use port:<1-65535>"))
            });
        }
        let Some(p) = s.strip_prefix("path:") else {
            return Err(Error::Invalid(format!(
                "unknown resource `{s}`; use path:<glob> or port:<n>"
            )));
        };
        let p = normalize(p);
        if p.starts_with('/') {
            return Err(Error::Invalid(format!(
                "lease paths are relative to the repository root, e.g. path:src/**; got `{s}`"
            )));
        }
        if p.is_empty() || p.split('/').any(|seg| seg == "..") {
            return Err(Error::Invalid(format!(
                "`{s}` is not a usable path; use path:<glob> relative to the repository root"
            )));
        }
        Ok(Self::Path(p))
    }

    /// Whether two resources can refer to the same thing. Conservative for
    /// globs: when unsure, report an overlap.
    pub fn overlaps(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Port(a), Self::Port(b)) => a == b,
            (Self::Path(a), Self::Path(b)) => paths_overlap(a, b),
            _ => false,
        }
    }
}

impl fmt::Display for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(p) => write!(f, "path:{p}"),
            Self::Port(n) => write!(f, "port:{n}"),
        }
    }
}

/// Strip `./` prefixes, duplicate and trailing slashes.
pub fn normalize(p: &str) -> String {
    let mut p = p.trim();
    while let Some(rest) = p.strip_prefix("./") {
        p = rest;
    }
    let absolute = p.starts_with('/');
    let joined = p
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/");
    if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

fn is_glob(p: &str) -> bool {
    p.contains(['*', '?'])
}

fn static_prefix(p: &str) -> &str {
    p.find(['*', '?']).map_or(p, |i| &p[..i])
}

/// Does `pattern` cover `path` (or a directory containing it)?
pub fn matches(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').collect();
    let segs: Vec<&str> = path.split('/').collect();
    match_segments(&pat, &segs)
}

fn match_segments(pat: &[&str], segs: &[&str]) -> bool {
    match pat.split_first() {
        // Pattern exhausted: it matched `segs`' ancestor, which covers it.
        None => true,
        Some((&"**", rest)) => (0..=segs.len()).any(|i| match_segments(rest, &segs[i..])),
        Some((first, rest)) => segs
            .split_first()
            .is_some_and(|(s, tail)| match_segment(first, s) && match_segments(rest, tail)),
    }
}

/// Classic `*`/`?` wildcard match within a single segment.
fn match_segment(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while ti < t.len() {
        match p.get(pi) {
            Some('*') => {
                backtrack = Some((pi, ti));
                pi += 1;
            }
            Some(&c) if c == '?' || c == t[ti] => {
                pi += 1;
                ti += 1;
            }
            _ => match backtrack {
                Some((bp, bt)) => {
                    pi = bp + 1;
                    ti = bt + 1;
                    backtrack = Some((bp, bt + 1));
                }
                None => return false,
            },
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

fn paths_overlap(a: &str, b: &str) -> bool {
    match (is_glob(a), is_glob(b)) {
        (false, false) => matches(a, b) || matches(b, a),
        (false, true) => literal_overlaps_glob(a, b),
        (true, false) => literal_overlaps_glob(b, a),
        (true, true) => {
            let (pa, pb) = (static_prefix(a), static_prefix(b));
            pa.starts_with(pb) || pb.starts_with(pa)
        }
    }
}

/// The glob covers the literal path, or may match something inside it.
fn literal_overlaps_glob(literal: &str, glob: &str) -> bool {
    matches(glob, literal) || static_prefix(glob).starts_with(&format!("{literal}/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_wildcards() {
        assert!(matches("src/*.rs", "src/main.rs"));
        assert!(!matches("src/*.rs", "src/a/main.rs"));
        assert!(matches("src/**/*.rs", "src/a/b/main.rs"));
        assert!(matches("src/**/*.rs", "src/main.rs"));
        assert!(matches("src/ma?n.rs", "src/main.rs"));
        assert!(matches("**", "anything/at/all"));
        assert!(!matches("src/*.rs", "lib/main.rs"));
    }

    #[test]
    fn patterns_cover_children() {
        assert!(matches("src", "src/main.rs"));
        assert!(matches("src/*", "src/a/b.rs"));
        assert!(!matches("src", "srcs/main.rs"));
    }

    #[test]
    fn overlap_is_conservative_but_not_silly() {
        let p = |s: &str| Resource::parse(s).unwrap();
        assert!(p("path:src/**").overlaps(&p("path:src/store/db.rs")));
        assert!(p("path:src").overlaps(&p("path:src/**/*.rs")));
        assert!(p("path:src/a*").overlaps(&p("path:src/ab/**")));
        assert!(!p("path:src/a.rs").overlaps(&p("path:src/*.md")));
        assert!(!p("path:src").overlaps(&p("path:*.rs")));
        assert!(!p("path:src/a*").overlaps(&p("path:src/b*")));
        assert!(p("port:3000").overlaps(&p("port:3000")));
        assert!(!p("port:3000").overlaps(&p("path:3000")));
    }

    #[test]
    fn parse_normalizes_and_rejects() {
        assert_eq!(
            Resource::parse("path:./src//store/").unwrap(),
            Resource::Path("src/store".into())
        );
        assert!(Resource::parse("path:/etc/passwd").is_err());
        assert!(Resource::parse("path:../x").is_err());
        assert!(Resource::parse("port:99999").is_err());
        assert!(Resource::parse("file:x").is_err());
    }
}
