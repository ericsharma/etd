//! What the folder of a running session has changed, before any delivery
//! (Board #448, et-proto `review::FolderChanges`): not committed yet, or
//! since the session began. On the session's machine, for any member, as
//! `Exec` is, but only for a folder where a process of that session works.
//!
//! Read-only for the checkout: git runs with no optional locks, and the
//! working state is a tree made through a copy of the index (`check::tree`:
//! untracked files count, a large untracked folder does not), so neither the
//! files nor the index change; only git's objects get the new files' blobs.
//! The diff has the limits of op `changes` (`board/changes.rs`). A session on
//! Do not record shows nothing.
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{bail, Context};
use et_proto::board::session_ok;
use et_proto::review::{Commit, FolderChanges, MAX_COMMITS, MAX_DIFF};
use et_proto::Response;

use crate::logbook::processes::{self, Process};
use crate::server::State;

/// The longest the work takes; the app's request waits no longer.
const LIMIT: Duration = Duration::from_secs(30);

/// git's tree with nothing in it: where a repository with no commit before
/// the session, or none at all, starts.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

pub async fn serve(state: &State, session: &str, folder: &str, since_start: bool) -> Response {
    crate::logbook::answer(changes(state, session, folder, since_start).await, |json| Response::FolderChanges { json })
}

/// A manymux session of this machine.
struct Session {
    name: String,
    /// Its first process.
    pid: u32,
    /// When it began (Unix seconds; 0: its node does not say).
    began: u64,
}

async fn changes(state: &State, session: &str, folder: &str, since_start: bool) -> anyhow::Result<FolderChanges> {
    if !session_ok(session) {
        bail!("{session}: not a session's name");
    }
    let began = |s: &manymux::proto::SessionInfo| s.started.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let sessions = crate::mm::list(state.env()).await?;
    let sessions: Vec<Session> = sessions.iter().map(|s| Session { name: s.name.clone(), pid: s.pid, began: began(s) }).collect();
    let recorded = state.logbook().shows(session, "", false);
    let (session, folder) = (session.to_string(), PathBuf::from(folder));
    let work = tokio::task::spawn_blocking(move || look(&sessions, &processes::all(), &session, &folder, since_start, recorded));
    tokio::time::timeout(LIMIT, work).await.with_context(|| format!("git did not answer in {} s", LIMIT.as_secs()))??
}

/// What `folder` of `session` has changed. `all`: this user's processes;
/// `recorded`: the owner lets what the session does leave its machine.
fn look(
    sessions: &[Session],
    all: &[Process],
    session: &str,
    folder: &Path,
    since_start: bool,
    recorded: bool,
) -> anyhow::Result<FolderChanges> {
    let Some(this) = sessions.iter().find(|s| s.name == session) else { bail!("there is no session {session} on this machine") };
    let mut found = FolderChanges { folder: folder.display().to_string(), since_start, began: this.began, ..Default::default() };
    if !recorded {
        found.why = "Do not record: what this session does stays on its machine".into();
        return Ok(found);
    }
    let folder = real(folder);
    if !folder.is_absolute() || !in_session(all, this.pid).contains(&folder) {
        bail!("{} is not where {session} works", folder.display());
    }
    let Some(top) = git(&folder, &["rev-parse", "--show-toplevel"]).map(|t| real(Path::new(t.trim()))) else {
        found.why = "not in a git repository".into();
        return Ok(found);
    };
    found.top = top.display().to_string();
    found.others = sessions
        .iter()
        .filter(|s| s.name != session && in_session(all, s.pid).iter().any(|cwd| cwd.starts_with(&top)))
        .map(|s| s.name.clone())
        .collect();
    found.branch = git(&top, &["symbolic-ref", "-q", "--short", "HEAD"]).unwrap_or_default().trim().to_string();
    found.head = git(&top, &["rev-parse", "-q", "--verify", "HEAD^{commit}"]).unwrap_or_default().trim().to_string();
    let (_, tree) = crate::check::tree(&top).map_err(anyhow::Error::msg)?;
    let head = if found.head.is_empty() { EMPTY_TREE.to_string() } else { found.head.clone() };
    // The last commit before the session began; none: all of it is the session's.
    let start = match (this.began, found.head.is_empty()) {
        (0, _) => head.clone(),
        (_, true) => EMPTY_TREE.to_string(),
        (began, false) => {
            let before = git(&top, &["rev-list", "-1", &format!("--before=@{began}"), "HEAD"]).unwrap_or_default();
            Some(before.trim().to_string()).filter(|c| !c.is_empty()).unwrap_or_else(|| EMPTY_TREE.to_string())
        }
    };
    let count = |from: &str| {
        let names = git(&top, &["diff", "--name-only", "-z", "--no-renames", from, &tree, "--"]).unwrap_or_default();
        names.split('\0').filter(|n| !n.is_empty()).count()
    };
    (found.uncommitted, found.since_began) = (count(&head), count(&start));
    if since_start && !found.head.is_empty() && start != head {
        let range = if start == EMPTY_TREE { "HEAD".to_string() } else { format!("{start}..HEAD") };
        let log = git(
            &top,
            &["-c", "log.showSignature=false", "log", "--no-color", "--format=%H %ct %s", "-n", &MAX_COMMITS.to_string(), &range],
        );
        found.commits = log.unwrap_or_default().lines().filter_map(commit).collect();
    }
    found.from = if since_start { start } else { head };
    let listed = git(&top, &["diff", "--numstat", "-z", "-M", &found.from, &tree, "--"]).unwrap_or_default();
    found.files = crate::board::numstat(&listed).map_err(anyhow::Error::msg)?.0;
    let diff = diff(&top, &["diff", "--no-color", "--no-ext-diff", "--no-textconv", "-M", "-U3", &found.from, &tree, "--"]);
    (found.diff, found.cut) = crate::board::cut(&diff);
    Ok(found)
}

/// The folders where process `pid` and every process under it work.
fn in_session(all: &[Process], pid: u32) -> Vec<PathBuf> {
    let mut pids = vec![pid];
    let mut at = 0;
    while let Some(&parent) = pids.get(at) {
        let children: Vec<u32> = all.iter().filter(|p| p.parent == parent && !pids.contains(&p.pid)).map(|p| p.pid).collect();
        pids.extend(children);
        at += 1;
    }
    all.iter().filter(|p| pids.contains(&p.pid)).map(|p| real(&p.cwd)).collect()
}

/// The path with no link in it (macOS: `/tmp` is `/private/tmp`), else as it is.
fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut git = Command::new("git");
    git.arg("--no-optional-locks").arg("-C").arg(dir).args(args).stdin(Stdio::null()).stderr(Stdio::null());
    git
}

/// `git <args>` in `dir`: its output, or None when it fails.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git_command(dir, args).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The first `MAX_DIFF` bytes and one more of `git <args>`: `board::cut`
/// then says that it was cut.
fn diff(dir: &Path, args: &[&str]) -> String {
    let Ok(mut child) = git_command(dir, args).stdout(Stdio::piped()).spawn() else { return String::new() };
    let mut bytes = vec![];
    if let Some(out) = child.stdout.take() {
        let _ = out.take(MAX_DIFF as u64 + 1).read_to_end(&mut bytes);
    }
    let _ = child.kill();
    let _ = child.wait();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `<hash> <time> <subject>`.
fn commit(line: &str) -> Option<Commit> {
    let mut words = line.splitn(3, ' ');
    let (id, at) = (words.next()?, words.next()?.parse().ok()?);
    Some(Commit { id: id.into(), at, subject: words.next().unwrap_or_default().into() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, at: u64, args: &[&str]) -> String {
        let date = format!("@{at} +0000");
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
            .args(args)
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Times of commits, and when the session began.
    const BEFORE: u64 = 1_766_000_000;
    const BEGAN: u64 = BEFORE + 1000;
    const DURING: u64 = BEFORE + 2000;

    fn process(pid: u32, parent: u32, cwd: &Path) -> Process {
        Process { pid, parent, started: 0, cwd: cwd.to_path_buf() }
    }

    /// A clean folder, new and changed files, a binary one, the commits since
    /// the session began, another session in the same checkout, Do not
    /// record, a folder of another session, and one that is no repository.
    #[test]
    fn a_sessions_folder_says_what_changed_since_it_began() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, elsewhere) = (dir.path().join("app"), dir.path().join("notes"));
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        run(&repo, BEFORE, &["init", "-q"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        run(&repo, BEFORE, &["add", "-A"]);
        run(&repo, BEFORE, &["commit", "-q", "-m", "before"]);
        let before = run(&repo, BEFORE, &["rev-parse", "HEAD"]);
        // The agent works in src/ of the checkout; a shell of another session
        // in its top folder, a third elsewhere.
        let sessions = [
            Session { name: "task-7".into(), pid: 10, began: BEGAN },
            Session { name: "shell".into(), pid: 20, began: BEFORE },
            Session { name: "other".into(), pid: 30, began: BEFORE },
        ];
        let all = [process(10, 1, &repo), process(11, 10, &repo.join("src")), process(20, 1, &repo), process(30, 1, &elsewhere)];
        let of = |folder: &Path, since_start: bool| look(&sessions, &all, "task-7", folder, since_start, true).unwrap();

        // Clean: nothing to show.
        let clean = of(&repo, false);
        assert_eq!((clean.files.len(), clean.uncommitted, clean.since_began, clean.diff.as_str()), (0, 0, 0, ""));
        assert_eq!(
            (clean.head.as_str(), clean.from.as_str(), clean.branch.as_str(), clean.began),
            (before.as_str(), before.as_str(), "main", BEGAN)
        );
        assert_eq!(clean.others, ["shell"]);
        assert_eq!(real(Path::new(&clean.top)), real(&repo));

        // A commit in the session, then a change, a new file and a binary
        // one that are not committed.
        std::fs::write(repo.join("a.txt"), "one\ntwo\n").unwrap();
        run(&repo, DURING, &["commit", "-q", "-am", "in the session"]);
        let during = run(&repo, DURING, &["rev-parse", "HEAD"]);
        std::fs::write(repo.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(repo.join("src/new.rs"), "fn new() {}\n").unwrap();
        std::fs::write(repo.join("logo.png"), [0u8, 159, 146, 150, 0, 1]).unwrap();
        let now = of(&repo.join("src"), false);
        assert_eq!((now.from.as_str(), now.uncommitted, now.since_began, now.commits.len()), (during.as_str(), 3, 3, 0));
        let files: Vec<(&str, Option<u64>, Option<u64>)> = now.files.iter().map(|f| (f.path.as_str(), f.added, f.removed)).collect();
        assert_eq!(files, [("a.txt", Some(1), Some(0)), ("logo.png", None, None), ("src/new.rs", Some(1), Some(0))]);
        assert!(now.diff.contains("+three") && now.diff.contains("new file mode") && !now.diff.contains("+two"), "{}", now.diff);
        assert!(!now.cut);
        // Since the session began: from the commit before it, with its commit.
        let session = of(&repo, true);
        assert_eq!((session.from.as_str(), session.since_start), (before.as_str(), true));
        assert_eq!(
            session.commits.iter().map(|c| (c.id.as_str(), c.at, c.subject.as_str())).collect::<Vec<_>>(),
            [(during.as_str(), DURING, "in the session")]
        );
        assert!(session.diff.contains("+two") && session.diff.contains("+three"));
        // The checkout and its index are as they were.
        assert_eq!(run(&repo, 0, &["status", "--porcelain"]), "M a.txt\n?? logo.png\n?? src/".trim());

        // Do not record: nothing at all.
        let quiet = look_with(&sessions, &all, &repo, false);
        assert_eq!(
            (quiet.why.as_str(), quiet.files.len(), quiet.diff.as_str(), quiet.top.as_str()),
            ("Do not record: what this session does stays on its machine", 0, "", "")
        );
        // Not where this session works, or no such session: an error.
        let err = |folder: &Path, name: &str| look(&sessions, &all, name, folder, false, true).unwrap_err().to_string();
        assert!(err(&elsewhere, "task-7").contains("is not where task-7 works"));
        assert!(err(dir.path(), "task-7").contains("is not where task-7 works"), "a folder above it");
        assert!(err(&repo, "gone").contains("no session gone"));
        // No repository there.
        let none = look(&sessions, &all, "other", &elsewhere, false, true).unwrap();
        assert_eq!((none.why.as_str(), none.files.len()), ("not in a git repository", 0));
    }

    fn look_with(sessions: &[Session], all: &[Process], folder: &Path, recorded: bool) -> FolderChanges {
        look(sessions, all, "task-7", folder, false, recorded).unwrap()
    }
}
