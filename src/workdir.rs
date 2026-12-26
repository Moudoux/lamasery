//! The directory tools start in. It is lamasery's own current directory, so
//! everything it launches inherits it; servers have their own `working_dir`.

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::term;

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// The current directory for display, with the home directory as `~`.
pub fn label() -> String {
    match std::env::current_dir() {
        Ok(d) => tilde(&d, home().as_deref()),
        Err(_) => "(no longer exists)".into(),
    }
}

/// Ask for a directory and change to it. Returns whether it changed.
pub fn change() -> Result<bool> {
    let before = std::env::current_dir().ok();
    let mut start = match &before {
        Some(d) => tilde(d, home().as_deref()),
        None => "~".into(),
    };
    if !start.ends_with('/') {
        start.push('/');
    }
    let entered = term::prompt(
        "Working directory for tools",
        &start,
        "tab complete · ctrl-w up one · ctrl-u clear · enter ok · esc cancel",
        &mut |typed| complete(typed, home().as_deref()),
        &mut |typed| {
            let typed = typed.trim_end();
            if typed.is_empty() {
                return Err("type a directory".into());
            }
            let dir = untilde(typed, home().as_deref());
            std::env::set_current_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))
        },
    )?;
    Ok(entered && std::env::current_dir().ok() != before)
}

fn tilde(dir: &Path, home: Option<&Path>) -> String {
    match home.and_then(|h| dir.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => dir.display().to_string(),
    }
}

/// Only `~` is special: `$` is common in real directory names.
fn untilde(typed: &str, home: Option<&Path>) -> PathBuf {
    match (typed.strip_prefix('~'), home) {
        (Some(""), Some(h)) => h.to_path_buf(),
        (Some(rest), Some(h)) if rest.starts_with('/') => h.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(typed),
    }
}

/// Complete the last part of `typed` to a directory, as far as it's
/// unambiguous. Also returns the matching names when there are several.
fn complete(typed: &str, home: Option<&Path>) -> (String, Vec<String>) {
    if typed == "~" {
        return ("~/".into(), Vec::new());
    }
    let (parent, part) = typed.split_at(typed.rfind('/').map_or(0, |i| i + 1));
    let dir = if parent.is_empty() {
        PathBuf::from(".")
    } else {
        untilde(parent, home)
    };
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.contains(char::is_control))
        .filter(|n| part.starts_with('.') || !n.starts_with('.'))
        .collect();
    names.sort();

    let exact: Vec<String> = names
        .iter()
        .filter(|n| n.starts_with(part))
        .cloned()
        .collect();
    let mut hits = if exact.is_empty() {
        let lower = part.to_lowercase();
        names.retain(|n| n.to_lowercase().starts_with(&lower));
        names
    } else {
        exact
    };
    if hits.len() == 1 {
        return (format!("{parent}{}/", hits.remove(0)), Vec::new());
    }
    let mut common = hits.first().cloned().unwrap_or_default();
    for n in &hits {
        while !n.starts_with(&common) {
            common.pop();
        }
    }
    // Names that differ in case may share less than what was typed.
    if common.chars().count() < part.chars().count() {
        common = part.to_string();
    }
    (format!("{parent}{common}"), hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde_both_ways() {
        let home = Some(Path::new("/home/me"));
        for (path, short) in [
            ("/home/me", "~"),
            ("/home/me/a b", "~/a b"),
            ("/home/meg", "/home/meg"),
            ("/", "/"),
        ] {
            assert_eq!(tilde(Path::new(path), home), short);
            assert_eq!(untilde(short, home), Path::new(path));
        }
        assert_eq!(untilde("~x/$id", home), Path::new("~x/$id"));
        assert_eq!(untilde("~/a", None), Path::new("~/a"));
    }

    #[test]
    fn completes_directories() {
        let home = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp/workdir");
        for d in ["code/lamasery", "code/lamp", "code/Zed", "code/.git"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        std::fs::write(home.join("code/lamb.txt"), "").unwrap();
        let c = |s: &str| complete(s, Some(&home));
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        assert_eq!(c("~"), ("~/".into(), vec![]));
        assert_eq!(c("~/c"), ("~/code/".into(), vec![]));
        assert_eq!(
            c("~/code/l"),
            ("~/code/lam".into(), names(&["lamasery", "lamp"]))
        );
        assert_eq!(c("~/code/lama"), ("~/code/lamasery/".into(), vec![]));
        assert_eq!(c("~/code/z"), ("~/code/Zed/".into(), vec![]));
        assert_eq!(c("~/code/.g"), ("~/code/.git/".into(), vec![]));
        assert_eq!(
            c("~/code/"),
            ("~/code/".into(), names(&["Zed", "lamasery", "lamp"]))
        );
        assert_eq!(c("~/code/nope"), ("~/code/nope".into(), vec![]));
        assert_eq!(c("~/missing/x"), ("~/missing/x".into(), vec![]));
    }
}
