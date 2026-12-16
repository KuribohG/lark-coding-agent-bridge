//! Git pathspecs for queries and workspace updates. Keep exclusion and glob semantics all
//! the way to the daemon, including the empty positive set ("everything").
use gix::glob::{wildmatch, wildmatch::Mode};
use std::io;

pub fn wild(pattern: &str, value: &str, mode: Mode) -> bool {
    wildmatch(pattern.as_bytes().into(), value.as_bytes().into(), mode)
}

pub fn qualify(prefix: &str, input: &str) -> String {
    let (magic, tail) = if input.starts_with(":(") && input.contains(')') {
        input.split_at(input.find(')').unwrap() + 1)
    } else if input.starts_with(":/") || input.starts_with(":!") || input.starts_with(":^") {
        input.split_at(2)
    } else {
        ("", input)
    };
    let top = magic == ":/"
        || magic
            .trim_start_matches(":(")
            .trim_end_matches(')')
            .split(',')
            .any(|x| x == "top");
    let mut parts: Vec<_> = if top || prefix.is_empty() {
        Vec::new()
    } else {
        prefix.split('/').collect()
    };
    for part in tail.split('/') {
        match part {
            "." | "" => (),
            ".." => {
                if parts.pop().is_none() {
                    return ":(outside-workspace)".into();
                }
            }
            _ => parts.push(part),
        }
    }
    let slash = if !parts.is_empty() && input.ends_with('/') {
        "/"
    } else {
        ""
    };
    format!("{magic}{}{slash}", parts.join("/"))
}

struct Pattern<'a> {
    text: &'a str,
    mode: Mode,
    exclude: bool,
    literal: bool,
}

impl Pattern<'_> {
    fn matches(&self, path: &str) -> bool {
        let p = self.text;
        if let Some(dir) = p.strip_suffix('/') {
            if path == dir || (self.mode.contains(Mode::IGNORE_CASE) && path.eq_ignore_ascii_case(dir)) {
                return false;
            }
            return Pattern { text: dir, ..*self }.matches(path);
        }
        if p.is_empty() || p == "." || path == p || path.strip_prefix(p).is_some_and(|s| s.starts_with('/')) {
            return true;
        }
        if self.mode.contains(Mode::IGNORE_CASE)
            && path.get(..p.len()).is_some_and(|s| s.eq_ignore_ascii_case(p))
            && (path.len() == p.len() || path.as_bytes()[p.len()] == b'/')
        {
            return true;
        }
        !self.literal && wild(p, path, self.mode)
    }
}

pub struct Paths<'a>(Vec<Pattern<'a>>);
impl<'a> Paths<'a> {
    pub fn query(paths: &'a [String], git: bool) -> io::Result<Self> {
        if git {
            return Self::new(paths);
        }
        Ok(Self(
            paths
                .iter()
                .map(|path| Pattern {
                    text: path.trim_end_matches('/'),
                    mode: Mode::empty(),
                    exclude: false,
                    literal: true,
                })
                .collect(),
        ))
    }

    pub fn new(paths: &'a [String]) -> io::Result<Self> {
        let mut patterns = Vec::new();
        for s in paths {
            let mut p = Pattern {
                text: s,
                mode: Mode::empty(),
                literal: false,
                exclude: false,
            };
            if let Some(rest) = s.strip_prefix(":(") {
                let (magic, tail) = rest
                    .split_once(')')
                    .ok_or_else(|| io::Error::other("invalid pathspec"))?;
                p.text = tail;
                for key in magic.split(',') {
                    match key {
                        "exclude" | "!" | "^" => p.exclude = true,
                        "top" => (),
                        "literal" => p.literal = true,
                        "glob" => p.mode |= Mode::NO_MATCH_SLASH_LITERAL,
                        "icase" => p.mode |= Mode::IGNORE_CASE,
                        _ => return Err(io::Error::other(format!("unsupported pathspec magic {key}"))),
                    }
                }
                if p.literal && p.mode.contains(Mode::NO_MATCH_SLASH_LITERAL) {
                    return Err(io::Error::other("glob and literal are incompatible"));
                }
            } else if s.starts_with(":!") || s.starts_with(":^") {
                p.exclude = true;
                p.text = &s[2..];
            } else if let Some(tail) = s.strip_prefix(":/") {
                p.text = tail;
            } else if s.starts_with(':') {
                return Err(io::Error::other(format!("unsupported pathspec {s}")));
            }
            patterns.push(p);
        }
        Ok(Self(patterns))
    }

    pub fn has_positive(&self) -> bool {
        self.0.iter().any(|p| !p.exclude)
    }

    pub fn matches(&self, path: &str) -> bool {
        let mut positive = false;
        let mut matched = false;
        for p in &self.0 {
            if p.exclude {
                if p.matches(path) {
                    return false;
                }
            } else {
                positive = true;
                matched |= p.matches(path);
            }
        }
        !positive || matched
    }

    pub fn unmatched<'b>(&'b self, files: &[serde_json::Value]) -> Option<&'b str> {
        self.unmatched_names(files.iter().filter_map(serde_json::Value::as_str))
    }

    pub fn unmatched_names<'b>(&self, files: impl Iterator<Item = &'b str> + Clone) -> Option<&str> {
        self.0
            .iter()
            .find(|p| !p.exclude && !files.clone().any(|s| p.matches(s)))
            .map(|p| p.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn read_filters() {
        for (spec, path, yes) in [
            ("*.py", "src/a.py", true),
            (":(icase)SRC/", "src/a.py", true),
            ("src/a.py/", "src/a.py", false),
            (":(glob)*.py", "src/a.py", false),
            (":(glob)src/**/*.py", "src/a.py", true),
            (":(literal)*.py", "a.py", false),
            (":(exclude)src", "src/a.py", false),
            (":!src", "docs/a", true),
        ] {
            assert_eq!(Paths::new(&[spec.into()]).unwrap().matches(path), yes, "{spec}");
        }
        assert_eq!(qualify("src", ":(exclude)../root"), ":(exclude)root");
        assert_eq!(qualify("src", ":(top,glob)*.c"), ":(top,glob)*.c");
    }
}
