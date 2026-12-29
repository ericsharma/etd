//! `etd check [--name <name>] -- <command> [args…]` (et-ios docs/PLAN-review.md
//! §2.1; the record is et-proto `review`): runs a check (build, tests, lint)
//! and appends its result to the git note of the tree of the working state,
//! so a commit of exactly that state has it in the owner's review.
//!
//! The tree is taken before the command starts, through a copy of the
//! checkout's index: the checkout's own index does not change. Untracked
//! files that are not ignored count, but no untracked folder with more than
//! 200 files or 10 MB (a build). The command runs with no shell, its output
//! on the terminal as usual; its exit code is this command's. Outside a git
//! checkout it runs, and nothing is recorded.
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use et_proto::review::{first, last, Check, MAX_CMD, MAX_NAME, NOTES_REF, TAIL_CHARS, TAIL_LINES};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::config::{self, Paths};
use crate::lock::Stop;

pub const USAGE: &str = "\
  etd check [--name <name>] -- <command> [args…]
                               runs a check (build, tests, lint) and records its exit code and the
                               end of its output on this exact state of the checkout (a git note
                               of its tree, on this machine only): a commit of exactly that state
                               has the check in the owner's review. Exits with the command's
                               status. Outside a git checkout it records nothing
  etd check --expected         the checks that your change since origin's main needs, by the
                               project's .etd/checks.json there, and how each stands on this
                               exact state";

/// An untracked folder with more files than this, or more bytes, is a build:
/// not in the tree.
const FOLDER_FILES: usize = 200;
const FOLDER_BYTES: u64 = 10 * 1024 * 1024;

/// How often a note is tried while another process holds the notes' ref.
const TRIES: u32 = 5;

/// How long the output is read on after the command ended: a process it left
/// running can keep the pipe open.
const DRAIN: Duration = Duration::from_secs(2);

pub async fn cli(paths: &Paths, rest: &[&str]) -> anyhow::Result<()> {
    if matches!(rest, ["help" | "--help" | "-h"]) {
        println!("{USAGE}");
        return Ok(());
    }
    match rest {
        ["--expected"] => return crate::evidence::expected(&std::env::current_dir()?),
        // For the script of op `changes`.
        ["--evidence", words @ ..] => return crate::evidence::cli(words),
        _ => {}
    }
    let (name, command) = parse(rest).map_err(|e| anyhow::anyhow!("{e}\nusage:\n{USAGE}"))?;
    let cwd = std::env::current_dir()?;
    let code = check(&cwd, &name, &command, &by(paths)).await?;
    std::process::exit(code)
}

/// `--name`, and the command.
fn parse(args: &[&str]) -> Result<(String, Vec<String>), String> {
    let mut args = args.iter().copied().peekable();
    let mut name = String::new();
    if args.peek() == Some(&"--name") {
        args.next();
        name = args.next().ok_or("--name: no name")?.to_string();
        if name.trim().is_empty() || name.chars().any(char::is_control) {
            return Err("--name: a name on one line".into());
        }
    }
    if args.peek() == Some(&"--") {
        args.next();
    } else if let Some(flag) = args.peek().filter(|a| a.starts_with('-')) {
        return Err(format!("{flag}: not an option of etd check"));
    }
    let command: Vec<String> = args.map(String::from).collect();
    if command.is_empty() {
        return Err("no command".into());
    }
    Ok((name, command))
}

/// Who runs it: the agent `<machine>/<session>`, or `you`.
fn by(paths: &Paths) -> String {
    let et_proto::board::Caller::Agent { session, .. } = crate::board::caller() else { return "you".into() };
    let key = config::load_key(&paths.key()).ok().flatten();
    let machine = key.and_then(|key| crate::board::own_name(paths, key.public()).ok());
    format!("{}/{session}", machine.unwrap_or_else(crate::network::machine_name))
}

/// Runs `command` in `dir` and records it as `name` (empty: the command line)
/// by `by`: its exit code.
pub(crate) async fn check(dir: &Path, name: &str, command: &[String], by: &str) -> anyhow::Result<i32> {
    let state = tree(dir);
    let (at, start) = (config::now_secs(), Instant::now());
    let (code, tail) = match run(command).await {
        Ok(ran) => ran,
        Err(e) => {
            eprintln!("etd check: {}: {e}", command[0]);
            let code = if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 };
            return Ok(code);
        }
    };
    let (top, tree) = match state {
        Ok(state) => state,
        Err(why) => {
            eprintln!("etd check: {why}: the result is not recorded");
            return Ok(code);
        }
    };
    let line = words(command);
    let name = if name.is_empty() { first(&line, MAX_NAME) } else { first(name, MAX_NAME) };
    let secs = start.elapsed().as_secs_f64().round() as u64;
    let check = Check { name, cmd: first(&line, MAX_CMD), code, at, secs, by: by.to_string(), tail };
    match note(&top, &tree, &serde_json::to_string(&check)?) {
        Ok(()) => eprintln!("etd check: \"{}\" (exit {code}) recorded on this state (tree {}): commit exactly it", check.name, &tree[..7]),
        Err(why) => eprintln!("etd check: not recorded: {why}"),
    }
    Ok(code)
}

/// The command line, each word as sh would read it back.
fn words(command: &[String]) -> String {
    let plain = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || "_-./:=@%+,".contains(c));
    let words: Vec<String> = command.iter().map(|w| if plain(w) { w.clone() } else { crate::ops::sh_word(w) }).collect();
    words.join(" ")
}

/// `git <args>` in `dir` with the index `index` (None: the checkout's own):
/// what it printed. An error: what git said.
fn git(dir: &Path, args: &[&str], index: Option<&Path>, input: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let mut git = Command::new("git");
    git.arg("-C").arg(dir).args(args).env("GIT_LITERAL_PATHSPECS", "1").env("GIT_OPTIONAL_LOCKS", "0");
    git.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(index) = index {
        git.env("GIT_INDEX_FILE", index);
    }
    let mut child = git.spawn().map_err(|e| format!("git: {e}"))?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(input).map_err(|e| format!("git: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("git: {e}"))?;
    match out.status.success() {
        true => Ok(out.stdout),
        false => {
            let said = String::from_utf8_lossy(&out.stderr);
            Err(format!("git {} said: {}", args[0], said.lines().last().unwrap_or("nothing").trim()))
        }
    }
}

fn text(out: Vec<u8>) -> String {
    String::from_utf8_lossy(&out).trim().to_string()
}

/// A copy of the checkout's index, removed with this.
struct TempIndex(PathBuf);

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("index.lock"));
    }
}

/// Copies a git index with its time. By that time git knows which files it must
/// read again: with a later one it takes an edit of the same size, made in the
/// second of the last `git add`, for no change.
pub(crate) fn copy_index(from: &Path, to: &Path) -> std::io::Result<()> {
    // Before the copy: an index written meanwhile is newer than this says, and
    // git only reads more.
    let time = std::fs::metadata(from)?.modified()?;
    std::fs::copy(from, to)?;
    std::fs::File::options().write(true).open(to)?.set_modified(time)
}

/// The checkout that holds `dir`, and the tree of its working state.
pub(crate) fn tree(dir: &Path) -> Result<(PathBuf, String), String> {
    let top = git(dir, &["rev-parse", "--show-toplevel"], None, None).map_err(|_| "not in a git checkout".to_string())?;
    let top = PathBuf::from(text(top));
    let own = top.join(text(git(&top, &["rev-parse", "--git-path", "index"], None, None)?));
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let temp = TempIndex(std::env::temp_dir().join(format!("etd-check-{}-{nanos}.index", std::process::id())));
    if own.exists() {
        copy_index(&own, &temp.0).map_err(|e| format!("copy {}: {e}", own.display()))?;
    }
    let index = Some(temp.0.as_path());
    git(&top, &["add", "-u"], index, None)?;
    let untracked = git(&top, &["ls-files", "-z", "-o", "--exclude-standard", "--directory", "--no-empty-directory"], index, None)?;
    let mut paths: Vec<u8> = vec![];
    for path in untracked.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        if path.ends_with(b"/") && !small(&top, path, index)? {
            continue;
        }
        paths.extend_from_slice(path);
        paths.push(0);
    }
    if !paths.is_empty() {
        git(&top, &["add", "--pathspec-from-file=-", "--pathspec-file-nul"], index, Some(&paths))?;
    }
    let tree = text(git(&top, &["write-tree"], index, None)?);
    Ok((top, tree))
}

/// The untracked folder `path` of `top` has at most `FOLDER_FILES` files that
/// are not ignored, of at most `FOLDER_BYTES`.
fn small(top: &Path, path: &[u8], index: Option<&Path>) -> Result<bool, String> {
    let folder = String::from_utf8_lossy(path);
    let files = git(top, &["ls-files", "-z", "-o", "--exclude-standard", "--", &folder], index, None)?;
    let files: Vec<&[u8]> = files.split(|b| *b == 0).filter(|p| !p.is_empty()).collect();
    if files.len() > FOLDER_FILES {
        return Ok(false);
    }
    let size = |f: &[u8]| std::fs::symlink_metadata(top.join(&*String::from_utf8_lossy(f))).map(|m| m.len()).unwrap_or(0);
    Ok(files.iter().map(|f| size(f)).sum::<u64>() <= FOLDER_BYTES)
}

/// Appends `line` to the note of `tree`; again while another process holds
/// the notes' ref.
fn note(top: &Path, tree: &str, line: &str) -> Result<(), String> {
    // The notes' commits are etd's, whoever runs it.
    let args = ["-c", "user.name=etd", "-c", "user.email=etd@localhost", "notes", "--ref", NOTES_REF, "append", "-m", line, tree];
    let mut tried = 0;
    loop {
        tried += 1;
        match git(top, &args, None, None) {
            Ok(_) => return Ok(()),
            Err(_) if tried < TRIES => std::thread::sleep(Duration::from_millis(100 * u64::from(tried))),
            Err(why) => return Err(why),
        }
    }
}

/// The last lines of a command's output, both streams; blank ones do not count.
#[derive(Default)]
struct Tail {
    lines: VecDeque<String>,
}

impl Tail {
    fn push(&mut self, line: &[u8]) {
        let line = String::from_utf8_lossy(line);
        // A progress bar: its last state.
        let line = line.trim_end_matches('\r').rsplit('\r').next().unwrap_or_default().trim_end();
        if line.trim().is_empty() {
            return;
        }
        self.lines.push_back(line.to_string());
        if self.lines.len() > TAIL_LINES {
            self.lines.pop_front();
        }
    }

    fn text(&self) -> String {
        last(&Vec::from(self.lines.clone()).join("\n"), TAIL_CHARS)
    }
}

/// Runs `command`, its output on this process's: its exit code (128 + the
/// signal that ended it) and its tail. SIGTERM and SIGHUP go on to it;
/// Ctrl-C reaches it from the terminal, and it is recorded as it ends.
async fn run(command: &[String]) -> std::io::Result<(i32, String)> {
    let mut stop = Stop::new();
    let mut child = tokio::process::Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let tail = Arc::new(Mutex::new(Tail::default()));
    let out = tokio::spawn(copy(child.stdout.take().expect("piped"), false, tail.clone()));
    let err = tokio::spawn(copy(child.stderr.take().expect("piped"), true, tail.clone()));
    let pid = child.id();
    let status = loop {
        tokio::select! {
            status = child.wait() => break status?,
            signal = stop.next() => {
                if let (Some(pid), Some(signal)) = (pid, signal) {
                    // SAFETY: a plain system call.
                    unsafe { libc::kill(pid as libc::pid_t, signal) };
                }
            }
        }
    };
    let _ = tokio::time::timeout(DRAIN, async { tokio::join!(out, err) }).await;
    use std::os::unix::process::ExitStatusExt;
    let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    let tail = tail.lock().unwrap_or_else(|e| e.into_inner()).text();
    Ok((code, tail))
}

/// Copies a stream of the command to this process's stdout (`err`: stderr),
/// and its lines into `tail`.
async fn copy(mut from: impl AsyncRead + Unpin, err: bool, tail: Arc<Mutex<Tail>>) {
    let mut buf = vec![0u8; 8192];
    let mut partial: Vec<u8> = vec![];
    let mut to: Option<Box<dyn Write + Send>> = Some(if err { Box::new(std::io::stderr()) } else { Box::new(std::io::stdout()) });
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if to.as_mut().is_some_and(|w| w.write_all(&buf[..n]).and_then(|()| w.flush()).is_err()) {
            to = None;
        }
        for &b in &buf[..n] {
            if b == b'\n' {
                tail.lock().unwrap_or_else(|e| e.into_inner()).push(&partial);
                partial.clear();
            } else {
                partial.push(b);
            }
        }
        // One endless line: its end is enough.
        if partial.len() > 4 * TAIL_CHARS {
            partial.drain(..partial.len() - TAIL_CHARS);
        }
    }
    if !partial.is_empty() {
        tail.lock().unwrap_or_else(|e| e.into_inner()).push(&partial);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The checks on `tree` of the repository at `dir`: each line of its note
    /// that reads as one.
    fn checks_of(dir: &Path, tree: &str) -> Vec<Check> {
        let out = Command::new("git").arg("-C").arg(dir).args(["notes", "--ref", NOTES_REF, "show", tree]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    fn parsed(args: &[&str]) -> Result<(String, Vec<String>), String> {
        parse(args)
    }

    #[test]
    fn parse_takes_a_name_and_the_command() {
        assert_eq!(parsed(&["--", "cargo", "test"]), Ok((String::new(), vec!["cargo".into(), "test".into()])));
        assert_eq!(parsed(&["--name", "tests", "--", "cargo", "test", "--", "-q"]).unwrap().1, ["cargo", "test", "--", "-q"]);
        assert_eq!(parsed(&["make"]).unwrap().1, ["make"]);
        assert!(parsed(&[]).is_err());
        assert!(parsed(&["--"]).is_err());
        assert!(parsed(&["--name"]).is_err());
        assert!(parsed(&["--force", "make"]).is_err());
        assert!(parsed(&["--name", "two\nlines", "make"]).is_err());
        assert_eq!(words(&["sh".into(), "-c".into(), "echo it's".into()]), r#"sh -c 'echo it'\''s'"#);
    }

    #[test]
    fn the_tail_keeps_the_last_lines_and_characters() {
        let mut tail = Tail::default();
        for n in 0..30 {
            tail.push(format!("line {n}\r").as_bytes());
            tail.push(b"   ");
        }
        tail.push(b"10%\r50%\r100%");
        let text = tail.text();
        assert_eq!(text.lines().count(), TAIL_LINES);
        assert!(text.starts_with("line 11\n") && text.ends_with("line 29\n100%"), "{text}");
        tail.push("ü".repeat(3000).as_bytes());
        assert_eq!(tail.text().chars().count(), TAIL_CHARS);
    }

    /// An edit of the same size, in the second of the last `git add`: the
    /// index says nothing changed, and only its own time tells git to look.
    #[test]
    fn an_edit_in_the_second_of_the_last_add_counts() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| text(super::git(repo, args, None, None).unwrap());
        git(&["init", "-q"]);
        // The test sets the times of the files, and cannot set this one.
        git(&["config", "core.trustctime", "false"]);
        let second = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let at = |file: &str| std::fs::File::options().write(true).open(repo.join(file)).unwrap().set_modified(second).unwrap();
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        at("a.txt");
        git(&["add", "a.txt"]);
        at(".git/index");
        std::fs::write(repo.join("a.txt"), "b\n").unwrap();
        at("a.txt");
        let (_, checked) = tree(repo).unwrap();
        assert_eq!(git(&["cat-file", "blob", &format!("{checked}:a.txt")]), "b");
    }

    /// A check counts for a commit of exactly the state it ran on: changed
    /// and new files count, a big untracked folder (a build) does not, and
    /// the checkout's own index stays as it was.
    #[tokio::test]
    async fn a_check_is_on_the_tree_that_a_commit_of_exactly_that_state_has() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "one"]);
        // A change, a new file and a new folder, a build, and a staged change.
        std::fs::write(repo.join("a.txt"), "changed\n").unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/new.rs"), "new\n").unwrap();
        std::fs::write(repo.join("b.txt"), "b\n").unwrap();
        std::fs::create_dir_all(repo.join("target")).unwrap();
        std::fs::write(repo.join("target/out"), "ignored\n").unwrap();
        let build = repo.join("dist");
        std::fs::create_dir_all(&build).unwrap();
        for n in 0..=FOLDER_FILES {
            std::fs::write(build.join(format!("{n}.js")), "x").unwrap();
        }
        git(&["add", "b.txt"]);
        let index = std::fs::read(repo.join(".git/index")).unwrap();

        let command = ["sh".to_string(), "-c".into(), "echo checked; echo it failed >&2; exit 3".into()];
        let code = check(&repo.join("src"), "", &command, "hub/task-7").await.unwrap();
        assert_eq!(code, 3);
        assert_eq!(std::fs::read(repo.join(".git/index")).unwrap(), index, "the checkout's index is as it was");
        assert_eq!(git(&["diff", "--cached", "--name-only"]), "b.txt");

        // Committed as it was checked (the build is not in it): the check is there.
        git(&["add", "a.txt", "src"]);
        git(&["commit", "-q", "-m", "two"]);
        let checks = checks_of(repo, &git(&["rev-parse", "HEAD^{tree}"]));
        let [one] = checks.as_slice() else { panic!("{checks:?}") };
        let line = "sh -c 'echo checked; echo it failed >&2; exit 3'";
        assert_eq!((one.name.as_str(), one.cmd.as_str(), one.code, one.by.as_str()), (line, line, 3, "hub/task-7"));
        // Both streams, in the order they were read.
        let mut tail: Vec<&str> = one.tail.lines().collect();
        tail.sort();
        assert_eq!(tail, ["checked", "it failed"]);
        // Again, by name: both are on that tree.
        check(repo, "lint", &["true".to_string()], "you").await.unwrap();
        let names: Vec<String> = checks_of(repo, &git(&["rev-parse", "HEAD^{tree}"])).into_iter().map(|c| c.name).collect();
        assert_eq!(names, [line, "lint"]);

        // One more change in the commit: not what was checked.
        std::fs::write(repo.join("b.txt"), "more\n").unwrap();
        git(&["commit", "-q", "-am", "three"]);
        assert_eq!(checks_of(repo, &git(&["rev-parse", "HEAD^{tree}"])), []);

        // Outside git: it runs, nothing is recorded.
        let away = tempfile::tempdir().unwrap();
        assert_eq!(check(away.path(), "", &["false".to_string()], "you").await.unwrap(), 1);
        assert_eq!(check(away.path(), "", &["/no/such/program".to_string()], "you").await.unwrap(), 127);
    }
}
