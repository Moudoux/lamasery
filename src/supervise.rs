//! `lamasery supervise -- <tool>`: run a tool and, when it ends, stop
//! everything it left running. Some tools start background daemons in their
//! own session, which neither closing the terminal nor signalling the process
//! group reaches. As a "child subreaper" this process becomes the parent of
//! such orphans, so everything the tool started stays below it in the process
//! tree.
//!
//! Processes in another cgroup are left alone: desktop apps opened through
//! the desktop and `systemd-run --user --scope` get their own, and are meant
//! to outlive the tool.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use libc::{c_int, pid_t};

/// How long leftovers get to exit after SIGTERM before SIGKILL.
const GRACE: Duration = Duration::from_secs(3);
/// When to give up on processes that even SIGKILL doesn't end.
const GIVE_UP: Duration = Duration::from_secs(5);

/// `argv` wrapped to run under the supervisor. Goes through /proc because
/// the binary may have been rebuilt since lamasery started.
pub fn wrap(argv: &[String]) -> Vec<String> {
    let exe = format!("/proc/{}/exe", std::process::id());
    let mut out = vec![exe, "supervise".into(), "--".into()];
    out.extend_from_slice(argv);
    out
}

/// Fail if `prog` can't be run, while the error can still be shown: the
/// supervisor's own goes to the tool's screen, which is gone right after.
pub fn check_program(prog: &str, path: Option<&str>) -> Result<()> {
    let runnable = |p: &Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let found = if prog.contains('/') {
        runnable(Path::new(prog))
    } else {
        let path = path
            .map(Into::into)
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        std::env::split_paths(&path).any(|d| runnable(&d.join(prog)))
    };
    if !found {
        bail!("cannot run {prog}: no such program");
    }
    Ok(())
}

/// Run `argv`, clean up after it, and exit the way it did.
pub fn run(argv: &[String]) -> Result<()> {
    let (prog, args) = argv.split_first().context("empty command")?;
    // SAFETY: plain syscalls on local, initialized data. Every signal is
    // blocked and the ones that matter are waited for in `wait_signal`, so
    // Ctrl-C and Ctrl-Z only reach the tool.
    let wake = unsafe {
        libc::prctl(libc::PR_SET_NAME, c"lamasery-tool".as_ptr());
        if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) != 0 {
            return Err(io::Error::last_os_error()).context("cannot supervise the tool");
        }
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut set);
        libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGCHLD, libc::SIGHUP, libc::SIGTERM] {
            libc::sigaddset(&mut set, sig);
        }
        set
    };

    let mut cmd = Command::new(prog);
    cmd.args(args);
    // SAFETY: both calls are async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            Ok(())
        });
    }
    // Reaped by `reap`, together with the orphans.
    let tool = cmd
        .spawn()
        .with_context(|| format!("cannot run {prog}"))?
        .id() as pid_t;

    let mut status = None;
    while status.is_none() {
        let sig = wait_signal(&wake, Duration::from_secs(1));
        status = reap(tool);
        // lamasery died or the terminal closed.
        if matches!(sig, Some(libc::SIGHUP | libc::SIGTERM)) {
            break;
        }
    }
    let late = stop_leftovers(tool, &wake);
    exit_like(status.or(late))
}

/// Wait for one of `set`, at most `timeout`.
fn wait_signal(set: &libc::sigset_t, timeout: Duration) -> Option<c_int> {
    let ts = libc::timespec {
        tv_sec: timeout.as_secs() as libc::time_t,
        tv_nsec: timeout.subsec_nanos().into(),
    };
    // SAFETY: `set` and `ts` are valid for the call.
    let sig = unsafe { libc::sigtimedwait(set, std::ptr::null_mut(), &ts) };
    (sig > 0).then_some(sig)
}

/// Collect every child that has exited; returns the tool's status if it was
/// among them.
fn reap(tool: pid_t) -> Option<ExitStatus> {
    let mut found = None;
    loop {
        let mut raw = 0;
        // SAFETY: `raw` is valid for the call.
        let pid = unsafe { libc::waitpid(-1, &mut raw, libc::WNOHANG) };
        if pid <= 0 {
            return found;
        }
        if pid == tool {
            found = Some(ExitStatus::from_raw(raw));
        }
    }
}

/// SIGTERM everything below us, then SIGKILL what remains after `GRACE`.
/// Returns the tool's status if it was still running until now.
fn stop_leftovers(tool: pid_t, wake: &libc::sigset_t) -> Option<ExitStatus> {
    let start = Instant::now();
    let mut asked = HashSet::new();
    let mut status = None;
    loop {
        status = status.or(reap(tool));
        // Rescan each time: exiting processes may orphan or start others.
        let left = leftovers();
        if left.is_empty() || start.elapsed() >= GIVE_UP {
            return status;
        }
        for pid in left {
            // SAFETY: only signals processes that descend from us.
            unsafe {
                if start.elapsed() >= GRACE {
                    libc::kill(pid, libc::SIGKILL);
                } else if asked.insert(pid) {
                    libc::kill(pid, libc::SIGTERM);
                    // A stopped process only sees it once continued.
                    libc::kill(pid, libc::SIGCONT);
                }
            }
        }
        wait_signal(wake, Duration::from_millis(50));
    }
}

/// Our living descendants that are in our cgroup.
fn leftovers() -> Vec<pid_t> {
    let cgroup = |pid: &str| std::fs::read(PathBuf::from("/proc").join(pid).join("cgroup")).ok();
    let own = cgroup("self");
    let mut children: HashMap<pid_t, Vec<pid_t>> = HashMap::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read(entry.path().join("stat")) else {
            continue;
        };
        if let Some((state, ppid)) = parse_stat(&stat)
            && !matches!(state, b'Z' | b'X')
        {
            children.entry(ppid).or_default().push(pid);
        }
    }
    let mut out = Vec::new();
    let mut todo = vec![std::process::id() as pid_t];
    while let Some(pid) = todo.pop() {
        for child in children.remove(&pid).unwrap_or_default() {
            todo.push(child);
            if cgroup(&child.to_string()) == own {
                out.push(child);
            }
        }
    }
    out
}

/// State and parent from /proc/<pid>/stat. The name before them is in
/// parentheses and can itself contain spaces and parentheses.
fn parse_stat(stat: &[u8]) -> Option<(u8, pid_t)> {
    let end = stat.iter().rposition(|&b| b == b')')?;
    let mut fields = OsStr::from_bytes(&stat[end + 1..])
        .to_str()?
        .split_ascii_whitespace();
    let state = *fields.next()?.as_bytes().first()?;
    Some((state, fields.next()?.parse().ok()?))
}

/// End with the tool's exit code or signal, so lamasery reports the same.
fn exit_like(status: Option<ExitStatus>) -> ! {
    if let Some(sig) = status.and_then(|s| s.signal()) {
        // SAFETY: plain syscalls; no core dump, the tool made its own.
        unsafe {
            libc::prctl(libc::PR_SET_DUMPABLE, 0);
            libc::signal(sig, libc::SIG_DFL);
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::raise(sig);
            libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
        }
    }
    std::process::exit(status.and_then(|s| s.code()).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_with_odd_names() {
        assert_eq!(parse_stat(b"12 (omp daemon) S 7 1 1"), Some((b'S', 7)));
        assert_eq!(parse_stat(b"12 (a) R 9 (b) Z 34 1"), Some((b'Z', 34)));
        assert_eq!(parse_stat(b"12 (cut"), None);
    }

    #[test]
    fn finds_programs() {
        assert!(check_program("/bin/sh", None).is_ok());
        assert!(check_program("sh", None).is_ok());
        assert!(check_program("sh", Some("/nonexistent")).is_err());
        assert!(check_program("/etc/passwd", None).is_err());
        assert!(check_program("/usr", None).is_err());
    }
}
