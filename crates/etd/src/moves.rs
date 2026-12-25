//! `etd move <machine>/<session> <machine>` (Board #120): a Claude Code
//! session goes on on another machine, with its conversation, its branch and
//! its uncommitted changes.
//!
//! A worker on the source (`etd move-out`) does the work, apart from whoever
//! asked: the asker may be the session itself, a third machine, or the app.
//! It writes its progress to `<state>/moves/<session>.json`, which
//! `etd move --status` prints. The target's side is `etd move-in <step>`, run
//! there through its etd (`Exec`):
//!
//! 1. `check`: the repository, a Claude login, disk, the session's name.
//!    Until this passes the source is not touched.
//! 2. The source waits for the end of the turn, ends the session, and sends a
//!    folder: a bundle of the commits origin does not have, two patches
//!    (staged, unstaged), the new files, the transcript.
//! 3. `take`: a worktree from that folder. `start`: claude in it. `running`:
//!    true once claude answered there.
//! 4. `done`: the source knows that it runs. On a failure `end` there (which
//!    says if claude answered after all: then the move is made), then `undo`,
//!    and the source starts its session again. When `end` gets no answer the
//!    source starts nothing: the conversation may run there (Board #148).
//!    A `start` that still runs there starts nothing after `end` or `undo`
//!    (`cancelled`, Board #262).
//!
//! The source's files (worktree, branch, transcript) always stay.
//!
//! A transcript belongs to a Claude account. Where the target has another
//! one, claude does not go on with it: in a terminal it asks a person first.
//! There `start` makes a copy with a new id (`claude -p --fork-session`; the
//! owner's decision on Board #120), and the session goes on with the copy.
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, ensure, Context};
use et_proto::board::{session_ok, Caller, Change, Op, Reply, Status, Who};
use et_proto::private;
use et_proto::{Request, Response};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;

use crate::config::{self, Paths};
use crate::logbook::claude::{Claude, Live, Reader};
use crate::tmux::Env;
use crate::{board, files, local, logbook, mm};

pub const USAGE: &str = "\
usage:
  etd move [<machine>/]<session> <machine>
                               a Claude Code session goes on on another machine, in a new
                               worktree there, after its current turn; the files here stay
  etd move --start [<machine>/]<session> <machine>
                               the same, and does not wait for the end (JSON)
  etd move --status [<machine>/]<session>
                               how far the last move of that session is (JSON)";

/// How long a move waits for the current turn to end.
const TURN: Duration = Duration::from_secs(3600);
/// How long claude on the target has for its first answer.
const FIRST_ANSWER: Duration = Duration::from_secs(180);
/// How long the copy for another account may take: less than an `Exec`.
const COPY: Duration = Duration::from_secs(100);
/// A dialog open this long on the target (looks, one a second) needs a person.
const DIALOG: u32 = 10;
/// How long a failed move tries to reach the target again.
const REACH: Duration = Duration::from_secs(60);
/// One step on another machine: `Exec` ends it after 120 s.
const STEP: Duration = Duration::from_secs(130);
/// Free space the target keeps.
const FREE_MARGIN: u64 = 2 * 1024 * 1024 * 1024;

/// How far a move is: `<state>/moves/<session>.json` on the source.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub session: String,
    pub to: String,
    /// `running`, `done` or `failed`.
    pub state: String,
    /// What happened, oldest first; the last line says how it ended.
    pub lines: Vec<String>,
    #[serde(default)]
    pub pid: u32,
}

/// What the source tells the target.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Work {
    /// Names this move on both machines.
    id: String,
    from: String,
    session: String,
    project: String,
    claude_session: String,
    /// The Claude organization the transcript belongs to.
    org: Option<String>,
    /// The worktree on the source, and claude's folder inside it.
    root: PathBuf,
    inside: PathBuf,
    /// Empty: a detached HEAD.
    branch: String,
    tip: String,
    /// Commits the target must have: what the bundle builds on.
    base: Vec<String>,
    /// There are commits that origin does not have.
    bundle: bool,
    /// Options of claude that go along.
    flags: Vec<String>,
    /// Bytes of the worktree and the transcript.
    size: u64,
}

/// What `take` made, kept on the target for the later steps.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Taken {
    work: Work,
    repo: PathBuf,
    dir: PathBuf,
    /// The transcript copy put there.
    transcript: PathBuf,
    /// Another account: claude runs a copy.
    fork: bool,
    /// The copy's id, once it is made.
    #[serde(default)]
    copy: Option<String>,
    /// The branch `take` made, or moved from this commit.
    branch: Option<(String, Option<String>)>,
    /// Older copies of the transcript, renamed: (now, before).
    renamed: Vec<(PathBuf, PathBuf)>,
    /// `start` was here: a session may run, or is about to.
    started: bool,
    /// The source took the move back: nothing starts here any more.
    #[serde(default)]
    cancelled: bool,
    /// Claude answered here: the session is this machine's now.
    #[serde(default)]
    runs: bool,
    /// For the source's progress.
    notes: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Checked {
    fork: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Running {
    runs: bool,
}

/// `text` as one word for sh.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn env() -> Env {
    std::env::vars().collect()
}

/// How far each move is, and the folder of a move while it leaves (`out-<id>`)
/// or after it arrived (`move-<id>`).
pub(crate) fn dir(paths: &Paths) -> PathBuf {
    paths.state.join("moves")
}

fn progress_file(paths: &Paths, session: &str) -> PathBuf {
    dir(paths).join(format!("{session}.json"))
}

fn alive(pid: u32) -> bool {
    // SAFETY: kill with signal 0 only checks that the process exists.
    pid > 0 && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
}

/// The move of `session` as its worker last wrote it.
fn progress(paths: &Paths, session: &str) -> anyhow::Result<Progress> {
    let mut p: Progress = config::read_json(&progress_file(paths, session))?.with_context(|| format!("no move of {session} here"))?;
    if p.state == "running" && !alive(p.pid) {
        p.state = "failed".into();
        p.lines.push(format!(
            "the move stopped half way (was etd restarted?): look for {session} on both machines; its files here are unchanged"
        ));
    }
    Ok(p)
}

// ---- git ----

fn git(dir: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
        .stdin(Stdio::null())
        .output()
        .context("run git")?;
    if !out.status.success() {
        bail!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

fn git_text(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    Ok(String::from_utf8_lossy(&git(dir, args)?).trim().to_string())
}

/// New files that git does not ignore, relative to `root`, each ended by NUL.
fn new_files(root: &Path) -> anyhow::Result<Vec<u8>> {
    git(root, &["ls-files", "--others", "--exclude-standard", "-z"])
}

fn sizes(root: &Path, list: &[u8]) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    let path = |name: &[u8]| root.join(std::ffi::OsStr::from_bytes(name));
    list.split(|b| *b == 0).filter(|n| !n.is_empty()).filter_map(|n| std::fs::symlink_metadata(path(n)).ok()).map(|m| m.len()).sum()
}

/// A merge or a rebase half way cannot be sent as patches.
fn half_way(root: &Path) -> anyhow::Result<()> {
    for name in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "rebase-merge", "rebase-apply"] {
        let path = root.join(git_text(root, &["rev-parse", "--git-path", name])?);
        ensure!(!path.exists(), "{} has a merge or rebase half way ({name}); finish it first", root.display());
    }
    ensure!(git(root, &["ls-files", "--unmerged"])?.is_empty(), "{} has merge conflicts; solve them first", root.display());
    Ok(())
}

// ---- claude ----

fn claude_dir(env: &Env) -> anyhow::Result<PathBuf> {
    Ok(match env.get("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => crate::ops::home(env)?.join(".claude"),
    })
}

/// The folder of `projects/` for claude started in `cwd`.
fn project_folder(cwd: &Path) -> String {
    cwd.display().to_string().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// The claude in this machine's manymux session.
async fn claude_in(env: &Env, session: &str) -> anyhow::Result<Option<Live>> {
    let sessions = mm::sessions(env).await?;
    let Some((_, leader)) = sessions.iter().find(|(name, _)| name == session) else {
        bail!("no session {session} here");
    };
    let leaders = [(*leader, session.to_string())].into_iter().collect();
    let parents = logbook::capture::parents(env).await?;
    let mut reader = Claude::from_env(env).context("no home directory")?;
    Ok(reader.live().into_iter().find(|l| logbook::capture::owner(l.pid, &leaders, &parents).is_some()))
}

/// claude's own word for its state: `idle` only at its prompt. (`Live` says
/// idle also for `waiting`, a question that is open: a turn half way.)
fn state_of(env: &Env, pid: u32) -> Option<String> {
    let file = claude_dir(env).ok()?.join(format!("sessions/{pid}.json"));
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    Some(json.get("status")?.as_str()?.to_string())
}

/// The options of a claude command line that go along. `ps` does not say
/// where a word ends, so this stops at the first word that is not an option
/// known here: a prompt that talks about options sets none.
fn flags_of(command_line: &str) -> Vec<String> {
    let mut words = command_line.split_whitespace().skip(1).peekable();
    let mut out = Vec::new();
    while let Some(word) = words.next() {
        let (name, value) = match word.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (word, None),
        };
        let keep = matches!(name, "--model" | "--effort" | "--permission-mode");
        match name {
            "--dangerously-skip-permissions" | "--allow-dangerously-skip-permissions" => out.push(word.to_string()),
            "--fork-session" => {}
            "--resume" | "-r" | "--session-id" | "--model" | "--effort" | "--permission-mode" => {
                let Some(value) = value.or_else(|| words.next().map(String::from)) else { break };
                let safe = !value.starts_with('-') && value.chars().all(|c| c.is_ascii_alphanumeric() || "._-[]".contains(c));
                if keep && safe {
                    out.extend([name.to_string(), value]);
                }
            }
            _ => break,
        }
    }
    out
}

/// `flags` without the ones that turn permissions off: that was allowed for
/// one machine, not for every machine.
fn flags_elsewhere(flags: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut words = flags.iter();
    while let Some(word) = words.next() {
        if word.contains("skip-permissions") {
            continue;
        }
        let Some(value) = words.next() else { break };
        if value != "bypassPermissions" {
            out.extend([word.clone(), value.clone()]);
        }
    }
    out
}

/// The shell command that goes on with a conversation in `dir`.
fn claude_command(dir: &Path, id: &str, flags: &[String], prompt: Option<&str>) -> String {
    let mut line = format!("cd {} && exec claude --resume {id}", quote(&dir.display().to_string()));
    for word in flags.iter().map(String::as_str).chain(prompt) {
        line.push(' ');
        line.push_str(&quote(word));
    }
    line
}

/// The organization of the last account that wrote to the transcript.
fn org_of(transcript: &str) -> Option<String> {
    let line = transcript.lines().rfind(|l| l.starts_with(r#"{"type":"session-owner""#))?;
    let json: serde_json::Value = serde_json::from_str(line).ok()?;
    Some(json.get("organizationUuid")?.as_str()?.to_string())
}

/// `claude auth status` here: `None` if nobody is logged in, else the
/// organization, when claude says it.
fn login() -> anyhow::Result<Option<Option<String>>> {
    let out =
        Command::new("claude").args(["auth", "status"]).stdin(Stdio::null()).output().context("run claude (is Claude Code installed?)")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let json: serde_json::Value = text.find('{').and_then(|at| serde_json::from_str(&text[at..]).ok()).unwrap_or_default();
    if json.get("loggedIn").and_then(|v| v.as_bool()) != Some(true) {
        return Ok(None);
    }
    Ok(Some(json.get("orgId").and_then(|v| v.as_str()).map(String::from)))
}

/// The transcript for its new place: `cwd` in `root` becomes `cwd` in `dir`.
/// Lines that name a worktree claude switched to go: they would send it to a
/// folder of the source. The text of the conversation stays as it is.
fn relocate(transcript: &str, root: &Path, dir: &Path) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    struct Line {
        #[serde(default, rename = "type")]
        kind: String,
        #[serde(default)]
        cwd: Option<PathBuf>,
    }
    let mut out = String::with_capacity(transcript.len());
    for line in transcript.lines() {
        // A line cut by a crash is no JSON: kept.
        let known = serde_json::from_str::<Line>(line).ok();
        if known.as_ref().is_some_and(|l| matches!(l.kind.as_str(), "worktree-state" | "relocated")) {
            continue;
        }
        match known.and_then(|l| l.cwd).and_then(|cwd| Some((cwd.strip_prefix(root).ok()?.to_path_buf(), cwd))) {
            Some((rest, cwd)) => {
                let new = if rest.as_os_str().is_empty() { dir.to_path_buf() } else { dir.join(rest) };
                // Inside a JSON string the quotes are escaped, so this finds only the field.
                let field = |p: &Path| anyhow::Ok(format!(r#""cwd":{}"#, serde_json::to_string(p)?));
                out.push_str(&line.replace(&field(&cwd)?, &field(&new)?));
            }
            None => out.push_str(line),
        }
        out.push('\n');
    }
    Ok(out)
}

/// What the transcript says after the prompt that holds `marker`: `None`: no
/// answer yet, `Ok`: an answer, `Err`: the API's error.
fn answer_after(transcript: &str, marker: &str) -> Option<Result<(), String>> {
    let mut asked = false;
    let mut said = None;
    for line in transcript.lines() {
        let Ok(json) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        match json.get("type").and_then(|t| t.as_str()) {
            Some("user") if !asked => asked = line.contains(marker),
            Some("assistant") if asked => {
                if json.get("isApiErrorMessage").and_then(|v| v.as_bool()) != Some(true) {
                    return Some(Ok(()));
                }
                let text = json.pointer("/message/content/0/text").and_then(|t| t.as_str()).unwrap_or("an API error");
                said = Some(Err(text.to_string()));
            }
            _ => {}
        }
    }
    said
}

// ---- asking the machines ----

async fn ask(paths: &Paths, request: &Request) -> anyhow::Result<UnixStream> {
    let socket = local::socket_path(paths);
    let mut stream = UnixStream::connect(&socket).await.with_context(|| format!("etd is not running here ({})", socket.display()))?;
    local::send(&mut stream, request).await?;
    Ok(stream)
}

/// Runs an `etd …` command on the machine `host`; returns the JSON it printed last.
async fn etd_on<T: DeserializeOwned>(paths: &Paths, host: &str, words: &[&str]) -> anyhow::Result<T> {
    let script = std::iter::once("etd".to_string()).chain(words.iter().map(|w| quote(w))).collect::<Vec<_>>().join(" ");
    let asked = async {
        let mut stream = ask(paths, &Request::ExecOn { host: host.to_string(), script }).await?;
        local::receive::<_, Response>(&mut stream).await?.context("etd closed the connection")
    };
    let reply = tokio::time::timeout(STEP, asked).await.with_context(|| format!("{host} did not answer in {} s", STEP.as_secs()))??;
    match reply {
        Response::ExecResult { output, exit_code, .. } => answer_of(host, &String::from_utf8_lossy(&output), exit_code),
        Response::Error(e) => bail!("{e}"),
        other => bail!("{host}: unexpected answer {other:?}"),
    }
}

fn answer_of<T: DeserializeOwned>(host: &str, output: &str, exit_code: Option<i32>) -> anyhow::Result<T> {
    if exit_code == Some(0) {
        let line = output.lines().rfind(|l| l.starts_with('{')).with_context(|| format!("{host}: no answer in {output:?}"))?;
        return serde_json::from_str(line).with_context(|| format!("{host}: {line}"));
    }
    if output.contains("usage:\n  etd  ") {
        bail!("etd on {host} is too old for `etd move`; update it");
    }
    bail!("{host}: {}", output.trim().trim_start_matches("Error: "))
}

/// Sends the folder `dir` to `to`; returns its path there.
async fn send_folder(paths: &Paths, dir: &Path, to: &str) -> anyhow::Result<String> {
    let request = Request::Send { paths: vec![dir.display().to_string()], to: to.to_string(), session: None };
    let mut stream = ask(paths, &request).await?;
    loop {
        match local::receive::<_, Response>(&mut stream).await?.context("etd closed the connection")? {
            Response::Progress { .. } => {}
            Response::Delivered { paths, .. } => return paths.into_iter().next().context("nothing was delivered"),
            Response::Error(e) => bail!("{e}"),
            other => bail!("unexpected answer {other:?}"),
        }
    }
}

// ---- the source ----

/// What moves, as it is now. Changes nothing.
struct Source {
    work: Work,
    live: Live,
    flags: Vec<String>,
}

async fn look(env: &Env, from: &str, session: &str, id: &str) -> anyhow::Result<Source> {
    let live = claude_in(env, session)
        .await?
        .with_context(|| format!("no Claude Code with a conversation runs in {session} (only Claude Code sessions move)"))?;
    let work = gather(from, session, id, &live)?;
    let out = Command::new("ps").args(["-o", "args=", "-p", &live.pid.to_string()]).output().context("run ps")?;
    let flags = flags_of(String::from_utf8_lossy(&out.stdout).trim());
    Ok(Source { work: Work { flags: flags_elsewhere(&flags), ..work }, live, flags })
}

fn gather(from: &str, session: &str, id: &str, live: &Live) -> anyhow::Result<Work> {
    let cwd = Path::new(&live.cwd);
    let root = PathBuf::from(
        git_text(cwd, &["rev-parse", "--show-toplevel"]).with_context(|| format!("{} is not in a git repository", live.cwd))?,
    );
    half_way(&root)?;
    let project = board::project_of(&root);
    let tip = git_text(&root, &["rev-parse", "--verify", "HEAD"]).context("the repository has no commit yet")?;
    // `-<commit>`: what origin has and the new commits build on.
    let list = git_text(&root, &["rev-list", "--boundary", "HEAD", "--not", "--remotes=origin"])?;
    let mut base: Vec<String> = list.lines().filter_map(|l| l.strip_prefix('-')).map(String::from).collect();
    let mut bundle = list.lines().any(|l| !l.starts_with('-'));
    if !bundle {
        base = vec![tip.clone()];
    } else if base.is_empty() {
        // No origin: the same repository starts with the same commit.
        base = git_text(&root, &["rev-list", "--max-parents=0", "HEAD"])?.lines().map(String::from).collect();
        // One commit is all there is: the target has it.
        bundle = !base.contains(&tip);
    }
    let transcript = std::fs::read_to_string(&live.transcript).with_context(|| live.transcript.display().to_string())?;
    let org = org_of(&transcript).or_else(|| login().ok().flatten().flatten());
    let size = sizes(&root, &git(&root, &["ls-files", "-z"])?) + sizes(&root, &new_files(&root)?) + transcript.len() as u64;
    Ok(Work {
        id: id.to_string(),
        from: from.to_string(),
        session: session.to_string(),
        project,
        claude_session: live.session_id.clone(),
        org,
        inside: cwd.strip_prefix(&root).unwrap_or(Path::new("")).to_path_buf(),
        branch: git_text(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"]).unwrap_or_default(),
        root,
        tip,
        base,
        bundle,
        flags: Vec::new(),
        size,
    })
}

/// Writes what moves into the new folder `dir`, which only this user can
/// open: the conversation is in it.
fn pack(work: &Work, transcript: &Path, dir: &Path) -> anyhow::Result<()> {
    private::make_dir(dir)?;
    let root = &work.root;
    if work.bundle {
        let file = dir.join("commits.bundle").display().to_string();
        // Not `--remotes=origin`: a fetch may have moved it since `gather`,
        // and `base` is what the target has.
        let base = work.base.iter().map(String::as_str);
        git(root, &["bundle", "create", "--quiet", &file, "HEAD", "--not"].into_iter().chain(base).collect::<Vec<_>>())?;
    }
    // Plain patches, whatever the user's diff settings are.
    let plain =
        ["--binary", "--full-index", "--no-renames", "--no-color", "--no-ext-diff", "--no-textconv", "--src-prefix=a/", "--dst-prefix=b/"];
    let diff = |more: &[&str]| git(root, &[&["diff"], &plain[..], more].concat());
    std::fs::write(dir.join("staged.patch"), diff(&["--cached", "HEAD"])?)?;
    std::fs::write(dir.join("unstaged.patch"), diff(&[])?)?;
    let new = new_files(root)?;
    if !new.is_empty() {
        let list = dir.join("new.list");
        // `./` before each name, so that none is an option of tar (`--checkpoint-action=…`).
        let names = new.split_inclusive(|b| *b == 0).flat_map(|name| [b"./", name].concat());
        std::fs::write(&list, names.collect::<Vec<u8>>())?;
        tar(root, &["-cf", &dir.join("new.tar").display().to_string(), "--null", "-T", &list.display().to_string()])?;
        std::fs::remove_file(list)?;
    }
    std::fs::copy(transcript, dir.join("transcript.jsonl")).context("copy the transcript")?;
    // Long tool results and subagents, next to the transcript.
    if transcript.with_extension("").is_dir() {
        let parent = transcript.parent().context("no folder")?;
        tar(parent, &["-cf", &dir.join("beside.tar").display().to_string(), &work.claude_session])?;
    }
    config::write_json(&dir.join("work.json"), work)
}

fn tar(dir: &Path, args: &[&str]) -> anyhow::Result<()> {
    run_tar(Command::new("tar").args(args), dir)
}

/// Extracts `archive` into `dir` for this user only, whatever modes it has.
fn untar_private(dir: &Path, archive: &Path) -> anyhow::Result<()> {
    let mut command = Command::new("tar");
    command.arg("--no-same-permissions").arg("-xf").arg(archive);
    // SAFETY: umask is async-signal-safe and touches no memory.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, || {
            libc::umask(0o077);
            Ok(())
        })
    };
    run_tar(&mut command, dir)
}

fn run_tar(command: &mut Command, dir: &Path) -> anyhow::Result<()> {
    // COPYFILE_DISABLE: no `._` files from macOS.
    let out = command.current_dir(dir).env("COPYFILE_DISABLE", "1").stdin(Stdio::null()).output().context("run tar")?;
    ensure!(out.status.success(), "tar: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// Ends the manymux session `name` here, and waits until it is gone.
fn end_session(name: &str) -> anyhow::Result<()> {
    let out = Command::new("/bin/sh").args(["-c", &board::end_script(name)]).stdin(Stdio::null()).output()?;
    ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout).trim());
    Ok(())
}

/// Starts `command` in the new manymux session `name` here, in a login shell.
fn start_session(env: &Env, name: &str, command: &str) -> anyhow::Result<()> {
    let shell = env.get("SHELL").filter(|s| !s.is_empty()).map_or("/bin/sh", String::as_str);
    let mm = mm::mm_path(env).context("manymux (mm) is not installed")?;
    let out =
        Command::new(mm).args(["new", "-d", "-n", name, "local", shell, "-lc", command]).stdin(Stdio::null()).output().context("run mm")?;
    ensure!(out.status.success(), "mm new: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

struct Worker<'a> {
    paths: &'a Paths,
    env: Env,
    progress: Progress,
    /// What the target made, once it did.
    taken: Option<Taken>,
    /// The target was asked to start claude.
    asked: bool,
}

impl Worker<'_> {
    fn say(&mut self, line: impl Into<String>) {
        self.progress.lines.push(line.into());
        self.save();
    }

    fn save(&self) {
        let _ = config::write_json(&progress_file(self.paths, &self.progress.session), &self.progress);
    }

    /// The whole move. An error: the session runs on the source, or the
    /// error says that it does not.
    async fn run(&mut self, id: &str) -> anyhow::Result<()> {
        let me = config::load_or_create_key(&self.paths.key())?.public();
        let from = board::own_name(self.paths, me)?;
        let (session, to) = (self.progress.session.clone(), self.progress.to.clone());
        ensure!(from != to, "{session} is on {to} already");
        let source = look(&self.env, &from, &session, id).await?;
        let tasks = self.board_tasks(&session).await?;
        let checked: Checked = etd_on(self.paths, &to, &["move-in", "check", &serde_json::to_string(&source.work)?]).await?;
        self.say(format!("{to} can take it: it has {}, a Claude login and enough disk", source.work.project));
        if checked.fork {
            self.say(format!("{to} has another Claude account: there it is a copy with a new id"));
        }
        if source.flags != source.work.flags {
            self.say(format!("{to} asks for permissions again: skipping them was allowed for {from}"));
        }
        let source = self.wait_for_the_turn(&from, &session, id, source).await?;

        end_session(&session).with_context(|| format!("{session} was not ended; it stays on {from}"))?;
        self.say(format!("{session} stopped on {from}"));
        let moved = self.send(&source, id, &to).await;
        let _ = std::fs::remove_dir_all(self.outbox(id));
        let taken = match moved {
            Ok(taken) => taken,
            Err(e) => match self.back(&source, id, &to, e).await {
                Some(e) => return Err(e),
                None => self.taken.take().context("nothing was taken")?,
            },
        };
        // It may forget the move now. An older etd has no such step, and did.
        let _ = etd_on::<Running>(self.paths, &to, &["move-in", "done", id]).await;
        for note in &taken.notes {
            self.say(note.clone());
        }
        self.board_follows(&session, &to, &tasks).await;
        self.say(format!("{session} runs on {to} in {}; the files on {from} stay in {}", taken.dir.display(), source.work.root.display()));
        Ok(())
    }

    fn outbox(&self, id: &str) -> PathBuf {
        dir(self.paths).join(format!("out-{id}"))
    }

    /// Returns at claude's prompt, with what moves as it is then.
    async fn wait_for_the_turn(&mut self, from: &str, session: &str, id: &str, first: Source) -> anyhow::Result<Source> {
        let end = tokio::time::Instant::now() + TURN;
        let (mut idle, mut unread, mut told) = (0, 0, String::new());
        let pid = first.live.pid;
        while idle < 2 {
            ensure!(alive(pid), "claude in {session} ended by itself");
            let Some(state) = state_of(&self.env, pid) else {
                // Caught while claude writes the file, or a claude without a status.
                unread += 1;
                ensure!(unread < 5, "Claude Code does not say whether it works; update it");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            unread = 0;
            idle = if state == "idle" { idle + 1 } else { 0 };
            if idle == 0 && state != told {
                self.say(match state.as_str() {
                    "waiting" => format!("{session} waits for your answer; it moves after this turn"),
                    _ => format!("{session} works; it moves after this turn"),
                });
                told = state;
            }
            ensure!(tokio::time::Instant::now() < end, "the turn did not end in {} min; {session} stays on {from}", TURN.as_secs() / 60);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        look(&self.env, from, session, id).await
    }

    /// Everything after the session stopped, up to claude's answer on `to`.
    async fn send(&mut self, source: &Source, id: &str, to: &str) -> anyhow::Result<Taken> {
        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        while alive(source.live.pid) {
            ensure!(tokio::time::Instant::now() < end, "claude (pid {}) still runs", source.live.pid);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Now nothing here writes to the worktree or the transcript.
        let work = Work { flags: source.work.flags.clone(), ..gather(&source.work.from, &source.work.session, id, &source.live)? };
        let _: Checked = etd_on(self.paths, to, &["move-in", "check", &serde_json::to_string(&work)?]).await?;
        let dir = self.outbox(id).join(format!("move-{id}"));
        pack(&work, &source.live.transcript, &dir)?;
        let there = send_folder(self.paths, &dir, to).await?;
        self.say(format!("sent to {to}"));
        let taken: Taken = etd_on(self.paths, to, &["move-in", "take", id, &there]).await?;
        self.taken = Some(taken.clone());
        self.asked = true;
        let _: Running = etd_on(self.paths, to, &["move-in", "start", id]).await?;
        self.say(format!("started on {to}; waiting for its first answer"));
        let end = tokio::time::Instant::now() + FIRST_ANSWER;
        loop {
            let running: Running = etd_on(self.paths, to, &["move-in", "running", id]).await?;
            if running.runs {
                return Ok(taken);
            }
            ensure!(tokio::time::Instant::now() < end, "claude on {to} gave no answer in {} s", FIRST_ANSWER.as_secs());
        }
    }

    /// After a failure: takes the move back on `to`, and starts the session
    /// here again. Returns `why` with how that went; None when claude runs on
    /// `to` after all (its answer was lost on the way).
    async fn back(&mut self, source: &Source, id: &str, to: &str, why: anyhow::Error) -> Option<anyhow::Error> {
        let command = claude_command(Path::new(&source.live.cwd), &source.live.session_id, &source.flags, None);
        let (session, from) = (&source.work.session, &source.work.from);
        if self.asked {
            match self.end_there(id, to).await {
                Ok(true) => return None,
                Ok(false) => {}
                Err(e) => {
                    return Some(why.context(format!(
                        "{session} may run on {to} now, and {to} did not say ({e:#}): it was not started on {from} again. \
                         If it does not run on {to}, start it on {from} with: {command}"
                    )));
                }
            }
        }
        let undone: anyhow::Result<Running> = etd_on(self.paths, to, &["move-in", "undo", id]).await;
        let undone = match undone {
            Ok(_) => String::new(),
            Err(e) => format!("; what was made on {to} may still be there ({e:#})"),
        };
        Some(match start_session(&self.env, session, &command) {
            Ok(()) => why.context(format!("not moved; {session} runs on {from} again{undone}")),
            Err(e) => {
                why.context(format!("not moved, and {session} did not start on {from} again ({e:#}). Start it with: {command}{undone}"))
            }
        })
    }

    /// Ends the session on `to`, unless claude answered there: then true.
    /// Asks for a while: often the link is what failed.
    async fn end_there(&mut self, id: &str, to: &str) -> anyhow::Result<bool> {
        let end = tokio::time::Instant::now() + REACH;
        loop {
            match etd_on::<Running>(self.paths, to, &["move-in", "end", id]).await {
                Ok(running) => return Ok(running.runs),
                // An older etd: `undo` does it all, as before.
                Err(e) if format!("{e:#}").contains("usage:") => return Ok(false),
                Err(e) if tokio::time::Instant::now() >= end => return Err(e),
                Err(_) => tokio::time::sleep(Duration::from_secs(5)).await,
            }
        }
    }

    // The Board: the session's tasks follow it.

    async fn board_tasks(&mut self, session: &str) -> anyhow::Result<Vec<u32>> {
        if board::hub(self.paths).is_none() {
            return Ok(Vec::new());
        }
        let reply = match board::ask_as(self.paths, agent(session), Op::Overview).await {
            Ok(reply) => reply,
            Err(e) => {
                self.say(format!("the Board did not answer, so its tasks stay as they are: {e:#}"));
                return Ok(Vec::new());
            }
        };
        let Reply::Overview { me, mine, .. } = reply else { return Ok(Vec::new()) };
        let doing: Vec<_> = mine.into_iter().filter(|t| matches!(&t.status, Status::Doing { by, .. } if *by == me)).collect();
        if let Some(t) = doing.iter().find(|t| t.budget.is_some()) {
            bail!("{session} is Autopilot's, for #{}: its budget and rules do not move", t.id);
        }
        if let Some(t) = doing.iter().find(|t| t.parent.is_some()) {
            bail!("{session} is a child agent, for #{}: its rules and its parent do not move", t.id);
        }
        // The Board gives the children of a session that ends to the owner.
        if let Ok(Reply::Tasks { tasks }) =
            board::ask_as(self.paths, agent(session), Op::List { all: false, for_: None, project: None }).await
        {
            if let Some(t) = tasks.iter().find(|t| t.parent.as_ref().is_some_and(|p| p.by == me && !p.ended)) {
                bail!("{session} waits for its child agent #{}; move it after that", t.id);
            }
        }
        Ok(doing.iter().map(|t| t.id).collect())
    }

    async fn board_follows(&mut self, session: &str, to: &str, tasks: &[u32]) {
        for &id in tasks {
            let change = Change::Give { to: Who::Agent(format!("{to}/{session}")) };
            let given = async {
                board::ask_as(self.paths, agent(session), Op::Change { id, change }).await?;
                etd_on::<Running>(self.paths, to, &["move-in", "claim", session, &id.to_string()]).await
            };
            match given.await {
                Ok(_) => self.say(format!("#{id} is {to}/{session}'s now")),
                Err(e) => self.say(format!("#{id} on the Board did not follow: {e:#}")),
            }
        }
    }
}

fn agent(session: &str) -> Caller {
    Caller::Agent { session: session.to_string(), claude_session: String::new(), project: String::new(), cwd: String::new() }
}

/// `etd move-out <session> <machine> <id>`: the worker (see the module comment).
async fn out(paths: &Paths, session: &str, to: &str, id: &str) -> anyhow::Result<()> {
    let progress = Progress { session: session.into(), to: to.into(), state: "running".into(), lines: Vec::new(), pid: std::process::id() };
    let mut worker = Worker { paths, env: env(), progress, taken: None, asked: false };
    worker.save();
    let done = worker.run(id).await;
    worker.progress.state = if done.is_ok() { "done" } else { "failed" }.into();
    if let Err(e) = done {
        worker.progress.lines.push(format!("{e:#}"));
    }
    worker.save();
    Ok(())
}

/// Starts the worker in its own session and environment: ending the manymux
/// session it was asked from must not end it.
async fn start(paths: &Paths, session: &str, to: &str) -> anyhow::Result<Progress> {
    ensure!(
        session_ok(session),
        "{session}: not a session name etd can move (letters, digits, - _ ., and it starts with a letter, a digit or _)"
    );
    let file = progress_file(paths, session);
    private::make_dir(&dir(paths))?;
    let lock = config::FileLock::take(&file.with_extension("lock"))?;
    if progress(paths, session).is_ok_and(|p| p.state == "running") {
        bail!("{session} is moving already");
    }
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("random: {e}"))?;
    let id = data_encoding::HEXLOWER.encode(&bytes);
    let mut command = Command::new(std::env::current_exe()?);
    command.args(["move-out", session, to, &id]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        let agents = name.starts_with("CLAUDE") && name != "CLAUDE_CONFIG_DIR";
        if agents || matches!(name.as_ref(), "AI_AGENT" | "MM_SESSION" | "TMUX" | "TMUX_PANE") || name.starts_with("ETD_BUDGET") {
            command.env_remove(name.as_ref());
        }
    }
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, || {
            libc::setsid();
            Ok(())
        })
    };
    let mut child = command.spawn().context("start the move")?;
    let first = Progress { session: session.into(), to: to.into(), state: "running".into(), lines: Vec::new(), pid: child.id() };
    // The worker writes over this at its start.
    if !progress(paths, session).is_ok_and(|p| p.pid == child.id()) {
        config::write_json(&file, &first)?;
    }
    drop(lock);
    // Reaped here while this runs, so `alive` sees its end.
    std::thread::spawn(move || child.wait());
    Ok(first)
}

// ---- the target ----

fn taken_file(paths: &Paths, id: &str) -> anyhow::Result<PathBuf> {
    ensure!(!id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit()), "{id}: not a move");
    Ok(dir(paths).join(format!("in-{id}.json")))
}

/// Held by each step that changes the move `id` here: when the link drops, a
/// step can still run while the source asks for the next one.
fn lock(paths: &Paths, id: &str) -> anyhow::Result<config::FileLock> {
    let file = taken_file(paths, id)?;
    private::make_dir(&dir(paths))?;
    config::FileLock::take(&file)
}

/// The move `id` as it is now, and its lock. None: no such move, or it is over.
fn locked(paths: &Paths, id: &str) -> anyhow::Result<Option<(config::FileLock, Taken)>> {
    let file = taken_file(paths, id)?;
    if !file.exists() {
        return Ok(None);
    }
    let lock = lock(paths, id)?;
    let Some(taken) = config::read_json(&file)? else {
        // `forget` removed it while this waited.
        let _ = std::fs::remove_file(file.with_extension("lock"));
        return Ok(None);
    };
    Ok(Some((lock, taken)))
}

/// [`locked`], for a step that goes on with the move: not after the source
/// took it back.
fn going_on(paths: &Paths, id: &str) -> anyhow::Result<(config::FileLock, Taken)> {
    let (lock, taken) = locked(paths, id)?.with_context(|| format!("no move {id} here: it is over, or was taken back"))?;
    ensure!(!taken.cancelled, "the move {id} was taken back");
    Ok((lock, taken))
}

/// Removes the state of the move `id`, by who holds its lock. The lock's file
/// goes too: who waits for it finds no move.
fn forget(paths: &Paths, id: &str) -> anyhow::Result<()> {
    let file = taken_file(paths, id)?;
    if file.exists() {
        std::fs::remove_file(&file)?;
    }
    let _ = std::fs::remove_file(file.with_extension("lock"));
    Ok(())
}

/// The repository of `work` here: `~/<project>`.
fn repo_of(env: &Env, work: &Work) -> anyhow::Result<PathBuf> {
    let mut parts = Path::new(&work.project).components();
    ensure!(matches!((parts.next(), parts.next()), (Some(Component::Normal(_)), None)), "{:?}: not a repository name", work.project);
    let repo = crate::ops::home(env)?.join(&work.project);
    ensure!(repo.join(".git").exists(), "no repository ~/{} there", work.project);
    Ok(repo)
}

/// Step 1: may the session come here? Fetches from origin if commits are
/// missing; changes nothing else. `arrived`: the folder of the move is here.
async fn check(env: &Env, work: &Work, arrived: bool) -> anyhow::Result<Checked> {
    ensure!(session_ok(&work.session), "{}: not a session name", work.session);
    ensure!(et_proto::logbook::valid_session_id(&work.claude_session), "{}: not a Claude session", work.claude_session);
    let repo = repo_of(env, work)?;
    let missing = || work.base.iter().find(|c| git(&repo, &["cat-file", "-e", &format!("{c}^{{commit}}")]).is_err());
    if missing().is_some() {
        let fetched = git(&repo, &["fetch", "--quiet", "origin"]);
        if let Some(commit) = missing() {
            let why = fetched.err().map(|e| format!(" ({e:#})")).unwrap_or_default();
            bail!("~/{} there does not have commit {}, also not from origin{why}", work.project, commit.get(..9).unwrap_or(commit));
        }
    }
    let org = login()?.context("Claude Code there is not logged in (`claude auth login`)")?;
    let (_, free) = et_proto::files::disk(&repo)?;
    // Three times: etd's store, the folder that arrives, the worktree. After
    // it arrived, the first two are on the disk.
    let times = if arrived { 1 } else { 3 };
    let need = work.size.saturating_mul(times).saturating_add(FREE_MARGIN);
    ensure!(free >= need, "not enough disk there: {} MB free, {} MB needed", free / 1_000_000, need / 1_000_000);
    ensure!(mm::available(env), "manymux (mm) is not installed there");
    mm::wait_for_service(env).await?;
    let sessions = if mm::node_running(env).await { mm::sessions(env).await? } else { Vec::new() };
    ensure!(!sessions.iter().any(|(name, _)| *name == work.session), "a session {} runs there already", work.session);
    let running = Claude::from_env(env).context("no home directory")?.live();
    ensure!(!running.iter().any(|l| l.session_id == work.claude_session), "this conversation runs there already");
    // Not known: as another account, which always works.
    Ok(Checked { fork: org.is_none() || org != work.org })
}

/// Step 3a: the worktree and the transcript, from the folder that arrived.
/// What it made is on disk before it makes the next thing, for `undo`.
async fn take(paths: &Paths, env: &Env, id: &str, folder: &Path) -> anyhow::Result<Taken> {
    // To the end: an `undo` that comes meanwhile takes back all of it.
    let _lock = lock(paths, id)?;
    let (folder, in_downloads) = arrived(paths, env, folder)?;
    let work: Work = config::read_json(&folder.join("work.json"))?.context("no work.json arrived")?;
    ensure!(work.id == id, "another move arrived");
    let fork = check(env, &work, true).await?.fork;
    let repo = repo_of(env, &work)?;
    let file = taken_file(paths, id)?;

    if work.bundle {
        let bundle = folder.join("commits.bundle").display().to_string();
        git(&repo, &["fetch", "--quiet", "--no-tags", &bundle, &format!("+HEAD:refs/etd-move/{id}")])?;
    }
    let name = format!("{}-{}", work.project, work.session);
    let dir = std::iter::once(name.clone())
        .chain((2..100).map(|n| format!("{name}-{n}")))
        .map(|n| repo.with_file_name(n))
        .find(|d| std::fs::symlink_metadata(d).is_err())
        .context("no free folder name")?;
    let mut taken = Taken { work, repo, dir, fork, ..Default::default() };
    let (branch, note) = plan_branch(&taken.repo, &taken.work)?;
    taken.notes.extend(note);
    taken.branch = branch;
    config::write_json(&file, &taken)?;
    add_worktree(&taken)?;

    let (work, dir) = (taken.work.clone(), taken.dir.clone());
    for (patch, more) in [("staged.patch", &["--index"][..]), ("unstaged.patch", &[])] {
        let patch = folder.join(patch);
        if std::fs::metadata(&patch)?.len() > 0 {
            git(&dir, &[&["apply", "--binary", "--whitespace=nowarn"], more, &[&patch.display().to_string()]].concat())?;
        }
    }
    let new = folder.join("new.tar");
    if new.exists() {
        tar(&dir, &["-xf", &new.display().to_string()])?;
    }
    let cwd = dir.join(&work.inside);
    std::fs::create_dir_all(&cwd)?;

    // The conversation, for claude started in `cwd`.
    let projects = claude_dir(env)?.join("projects");
    let name = format!("{}.jsonl", work.claude_session);
    taken.transcript = projects.join(project_folder(&cwd.canonicalize()?)).join(&name);
    // An older copy (it was here before) must not be found instead.
    for old in std::fs::read_dir(&projects).into_iter().flatten().flatten().map(|d| d.path().join(&name)).filter(|p| p.is_file()) {
        let now = old.with_extension(format!("jsonl.before-{id}"));
        taken.renamed.push((now.clone(), old.clone()));
        config::write_json(&file, &taken)?;
        std::fs::rename(&old, &now)?;
    }
    config::write_json(&file, &taken)?;
    put_conversation(&folder, &work, &dir, &taken.transcript)?;
    if let Some(config) = board::claude_config() {
        board::trust(&config, &cwd.canonicalize()?);
    }
    if in_downloads {
        files::unshare(paths, &files::downloads(env)?, &folder.display().to_string())?;
    } else {
        std::fs::remove_dir_all(&folder)?;
    }
    Ok(taken)
}

/// The folder that arrived, and whether it is in the downloads folder: an
/// etd before 0.0.43, not started again after its update, puts it there.
fn arrived(paths: &Paths, env: &Env, folder: &Path) -> anyhow::Result<(PathBuf, bool)> {
    let folder = folder.display().to_string();
    match files::inside(&dir(paths), &folder) {
        Ok(folder) => Ok((folder, false)),
        Err(_) => Ok((files::inside(&files::downloads(env)?, &folder)?, true)),
    }
}

/// Writes the conversation in `folder` to `transcript`, with what was beside
/// it, for claude in the worktree `dir`. For this user only: a conversation
/// can hold secrets.
fn put_conversation(folder: &Path, work: &Work, dir: &Path, transcript: &Path) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(folder.join("transcript.jsonl"))?;
    let text = relocate(&text, &work.root, dir)?;
    private::write(transcript, text.as_bytes())?;
    let results = folder.join("beside.tar");
    if results.exists() {
        untar_private(transcript.parent().context("no folder")?, &results)?;
    }
    Ok(())
}

type Branch = Option<(String, Option<String>)>;

/// How the worktree gets the branch: a new one, or the one there moved
/// forward. `None` with a note: a detached HEAD, because the branch there is
/// checked out or has other commits.
fn plan_branch(repo: &Path, work: &Work) -> anyhow::Result<(Branch, Option<String>)> {
    let branch = &work.branch;
    if branch.is_empty() {
        return Ok((None, None));
    }
    let full = format!("refs/heads/{branch}");
    let Ok(old) = git_text(repo, &["rev-parse", "--verify", "--quiet", &full]) else {
        return Ok((Some((branch.clone(), None)), None));
    };
    let detached = |why: &str| Ok((None, Some(format!("{branch} {why} there, so the worktree has its commits with no branch"))));
    let used = format!("branch {full}");
    if git_text(repo, &["worktree", "list", "--porcelain"])?.lines().any(|l| l == used) {
        return detached("is checked out in another folder");
    }
    if git(repo, &["merge-base", "--is-ancestor", &old, &work.tip]).is_err() {
        return detached("has other commits");
    }
    Ok((Some((branch.clone(), Some(old))), None))
}

fn add_worktree(taken: &Taken) -> anyhow::Result<()> {
    let (repo, tip) = (&taken.repo, &taken.work.tip);
    let dir = taken.dir.display().to_string();
    let Some((branch, old)) = &taken.branch else {
        return git(repo, &["worktree", "add", "--quiet", "--detach", &dir, tip]).map(drop);
    };
    let how = if old.is_some() { "-B" } else { "-b" };
    git(repo, &["worktree", "add", "--quiet", "--no-track", how, branch, &dir, tip])?;
    if old.is_none() && git(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{branch}")]).is_ok() {
        git(repo, &["branch", "--quiet", &format!("--set-upstream-to=origin/{branch}"), branch])?;
    }
    Ok(())
}

/// The first prompt on the target. It holds the move's id (`answer_after`).
fn prompt(taken: &Taken, here: &str) -> String {
    let work = &taken.work;
    let place = match &taken.branch {
        Some((branch, _)) => format!("on branch {branch}"),
        None => "on a detached HEAD".to_string(),
    };
    format!(
        "etd moved this session from {} to {here} (etd move {}). Your worktree is now {} ({place}), with the same commits, uncommitted \
         changes and new files; {} was its path on {}. Files that git ignores, running processes and anything outside the worktree did not \
         come along. Use only the new path. Answer in one line that you are ready, and do nothing else until you are asked.",
        work.from,
        work.id,
        taken.dir.display(),
        work.root.display(),
        work.from,
    )
}

/// Another account's conversation: a copy of it for the account here, with the
/// first prompt answered. Returns the copy's id.
async fn copy_here(work: &Work, cwd: &Path, words: &str) -> anyhow::Result<String> {
    let mut claude = tokio::process::Command::new("claude");
    claude.args(["-p", "--resume", &work.claude_session, "--fork-session", "--output-format", "json"]).args(&work.flags).arg(words);
    // Its hooks tell the Board about the session it will run in.
    claude.env("MM_SESSION", &work.session).current_dir(cwd).stdin(Stdio::null()).kill_on_drop(true);
    let out =
        tokio::time::timeout(COPY, claude.output()).await.with_context(|| format!("claude made no copy in {} s", COPY.as_secs()))??;
    let text = String::from_utf8_lossy(&out.stdout);
    let json: serde_json::Value = text.lines().rfind(|l| l.starts_with('{')).and_then(|l| serde_json::from_str(l).ok()).unwrap_or_default();
    let field = |name: &str| json.get(name).and_then(|v| v.as_str()).unwrap_or_default();
    if !out.status.success() || json.get("is_error").and_then(|v| v.as_bool()) != Some(false) {
        let said =
            if field("result").is_empty() { String::from_utf8_lossy(&out.stderr).trim().to_string() } else { field("result").to_string() };
        bail!("claude made no copy: {said}");
    }
    let copy = field("session_id");
    ensure!(et_proto::logbook::valid_session_id(copy) && copy != work.claude_session, "claude made no copy: {copy:?}");
    Ok(copy.to_string())
}

/// Step 3b: claude in the worktree, in a manymux session of the same name.
/// The copy takes long, and the source may take the move back meanwhile: then
/// nothing starts.
async fn start_here(paths: &Paths, env: &Env, id: &str) -> anyhow::Result<()> {
    let me = config::load_or_create_key(&paths.key())?.public();
    let here = board::own_name(paths, me)?;
    let file = taken_file(paths, id)?;
    let taken = {
        let (_lock, mut taken) = going_on(paths, id)?;
        ensure!(!taken.started, "the move {id} was started already");
        // Not after `mm new`: a cut there would leave a session `undo` does not end.
        taken.started = true;
        config::write_json(&file, &taken)?;
        taken
    };
    let words = prompt(&taken, &here);
    let (cwd, flags) = (taken.dir.join(&taken.work.inside), &taken.work.flags);
    let copy = if taken.fork { Some(copy_here(&taken.work, &cwd, &words).await?) } else { None };

    // Held until the session is there: `end` comes before it, or ends it.
    let (_lock, mut now) = going_on(paths, id).inspect_err(|_| {
        // `undo` does not know this copy.
        if let Some(copy) = &copy {
            remove_copy(&taken.transcript, copy);
        }
    })?;
    let command = match &copy {
        Some(copy) => claude_command(&cwd, copy, flags, None),
        None => claude_command(&cwd, &taken.work.claude_session, flags, Some(&words)),
    };
    now.copy = copy;
    config::write_json(&file, &now)?;
    start_session(env, &now.work.session, &command)
}

/// Removes the conversation `copy`, made from `transcript`.
fn remove_copy(transcript: &Path, copy: &str) {
    let _ = std::fs::remove_file(transcript.with_file_name(format!("{copy}.jsonl")));
}

/// Step 3c: claude answered in the new session. Waits up to 20 s for it.
async fn running(paths: &Paths, env: &Env, id: &str) -> anyhow::Result<bool> {
    let (lock, taken) = going_on(paths, id)?;
    drop(lock);
    if taken.runs {
        return Ok(true);
    }
    let marker = format!("(etd move {id})");
    let (mut said, mut dialog) = (None, 0);
    let expected = taken.copy.as_ref().unwrap_or(&taken.work.claude_session);
    for _ in 0..20 {
        let live = claude_in(env, &taken.work.session).await.context("claude ended at once there")?;
        if let Some(live) = live {
            let state = state_of(env, live.pid).unwrap_or_default();
            dialog = if state == "waiting" { dialog + 1 } else { 0 };
            ensure!(dialog < DIALOG, "claude there asks something before it goes on");
            // A copy has its answer already: it runs when it is at its prompt.
            let ready = live.session_id == *expected && (taken.copy.is_none() || state == "idle");
            match answer_after(&std::fs::read_to_string(&live.transcript)?, &marker) {
                Some(Ok(())) if ready => {
                    // `end` may have been here since: then it does not run.
                    let (_lock, mut taken) = going_on(paths, id)?;
                    // It runs: the move is over here.
                    if taken.work.bundle {
                        let _ = git(&taken.repo, &["update-ref", "-d", &format!("refs/etd-move/{id}")]);
                    }
                    // Kept until the source knows (`done`).
                    taken.runs = true;
                    config::write_json(&taken_file(paths, id)?, &taken)?;
                    return Ok(true);
                }
                Some(Err(e)) => said = Some(e),
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if let Some(e) = said {
        bail!("claude there said: {e}");
    }
    Ok(false)
}

/// The source knows that claude runs here: nothing to take back any more.
fn done(paths: &Paths, id: &str) -> anyhow::Result<()> {
    match locked(paths, id)? {
        Some((_lock, taken)) if taken.runs => forget(paths, id),
        _ => Ok(()),
    }
}

/// Step 4: ends the session here, unless claude answered in it: then true,
/// and it goes on. After false nothing starts here, also not from a `start`
/// that still runs.
fn end(paths: &Paths, id: &str) -> anyhow::Result<bool> {
    let Some((_lock, mut taken)) = locked(paths, id)? else { return Ok(false) };
    if !taken.runs {
        cancel(paths, &mut taken)?;
    }
    Ok(taken.runs)
}

/// Nothing starts here any more, and what started ends. By who holds the lock.
fn cancel(paths: &Paths, taken: &mut Taken) -> anyhow::Result<()> {
    let file = taken_file(paths, &taken.work.id)?;
    taken.cancelled = true;
    config::write_json(&file, taken)?;
    if taken.started {
        end_session(&taken.work.session)?;
        taken.started = false;
        config::write_json(&file, taken)?;
    }
    Ok(())
}

/// Step 4: removes what this move made here, and nothing else. All of it is
/// still on the source.
fn undo(paths: &Paths, env: &Env, id: &str) -> anyhow::Result<()> {
    // Waits for a `take` that still runs.
    let _lock = lock(paths, id)?;
    // The folder that arrived, if `take` did not get to its end.
    let arrived = dir(paths).join(format!("move-{id}"));
    if arrived.is_dir() {
        std::fs::remove_dir_all(&arrived)?;
    }
    // From an older etd (`arrived`).
    let downloads = files::downloads(env)?;
    let arrived = downloads.join(format!("move-{id}"));
    if arrived.is_dir() {
        files::unshare(paths, &downloads, &arrived.display().to_string())?;
    }
    let Some(mut taken) = config::read_json::<Taken>(&taken_file(paths, id)?)? else { return forget(paths, id) };
    if taken.runs {
        return Ok(()); // an older source's: the session is in use
    }
    cancel(paths, &mut taken)?;
    if taken.dir.join(".git").exists() {
        git(&taken.repo, &["worktree", "remove", "--force", &taken.dir.display().to_string()])?;
    }
    if let Some((branch, old)) = &taken.branch {
        let full = format!("refs/heads/{branch}");
        // Only while it is where this move put it.
        if git_text(&taken.repo, &["rev-parse", "--verify", "--quiet", &full]).is_ok_and(|at| at == taken.work.tip) {
            match old {
                Some(old) => git(&taken.repo, &["update-ref", &full, old, &taken.work.tip])?,
                None => git(&taken.repo, &["branch", "--quiet", "-D", branch])?,
            };
        }
    }
    if taken.work.bundle {
        let _ = git(&taken.repo, &["update-ref", "-d", &format!("refs/etd-move/{id}")]);
    }
    if !taken.transcript.as_os_str().is_empty() {
        let _ = std::fs::remove_file(&taken.transcript);
        let _ = std::fs::remove_dir_all(taken.transcript.with_extension(""));
        if let Some(copy) = &taken.copy {
            remove_copy(&taken.transcript, copy);
        }
    }
    for (now, before) in &taken.renamed {
        if now.is_file() && !before.exists() {
            std::fs::rename(now, before)?;
        }
    }
    forget(paths, id)
}

// ---- the commands ----

/// `etd move-in <step> …`, run by the source (see the module comment).
/// Prints JSON.
pub async fn cli_in(paths: &Paths, args: &[&str]) -> anyhow::Result<()> {
    let env = env();
    let runs = |runs| serde_json::to_string(&Running { runs });
    let line = match args {
        ["check", work] => serde_json::to_string(&check(&env, &serde_json::from_str(work)?, false).await?)?,
        ["take", id, folder] => serde_json::to_string(&take(paths, &env, id, Path::new(folder)).await?)?,
        ["start", id] => {
            start_here(paths, &env, id).await?;
            runs(false)?
        }
        ["running", id] => runs(running(paths, &env, id).await?)?,
        ["end", id] => runs(end(paths, id)?)?,
        ["done", id] => {
            done(paths, id)?;
            runs(true)?
        }
        ["undo", id] => {
            undo(paths, &env, id)?;
            runs(false)?
        }
        ["claim", session, task] => {
            board::ask_as(paths, agent(session), Op::Change { id: task.parse()?, change: Change::Claim }).await?;
            runs(true)?
        }
        _ => bail!("{USAGE}"),
    };
    println!("{line}");
    Ok(())
}

/// `etd move-out …`: the worker that `start` runs.
pub async fn cli_out(paths: &Paths, args: &[&str]) -> anyhow::Result<()> {
    let [session, to, id] = args else { bail!("{USAGE}") };
    out(paths, session, to, id).await
}

/// `etd move …`.
pub async fn cli(paths: &Paths, args: &[&str]) -> anyhow::Result<()> {
    let me = config::load_or_create_key(&paths.key())?.public();
    let own = board::own_name(paths, me)?;
    let split = |who: &str| match who.split_once('/') {
        Some((machine, session)) => (machine.to_string(), session.to_string()),
        None => (own.clone(), who.to_string()),
    };
    match args {
        ["--status", who] => {
            let (machine, session) = split(who);
            println!("{}", serde_json::to_string(&status(paths, &own, &machine, &session).await?)?);
        }
        ["--start", who, to] => {
            let (machine, session) = split(who);
            println!("{}", serde_json::to_string(&begin(paths, &own, &machine, &session, to).await?)?);
        }
        [who, to] if !who.starts_with('-') && !to.starts_with('-') => {
            let (machine, session) = split(who);
            begin(paths, &own, &machine, &session, to).await?;
            let itself = machine == own && std::env::var("MM_SESSION").is_ok_and(|s| s == session);
            if itself && std::env::var_os("CLAUDECODE").is_some() {
                println!("{session} moves to {to} when this turn ends. End it now: waiting here would hold the move up.");
                return Ok(());
            }
            follow(paths, &own, &machine, &session).await?;
        }
        _ => println!("{USAGE}"),
    }
    Ok(())
}

async fn begin(paths: &Paths, own: &str, machine: &str, session: &str, to: &str) -> anyhow::Result<Progress> {
    if machine == own {
        return start(paths, session, to).await;
    }
    etd_on(paths, machine, &["move", "--start", session, to]).await
}

async fn status(paths: &Paths, own: &str, machine: &str, session: &str) -> anyhow::Result<Progress> {
    if machine == own {
        return progress(paths, session);
    }
    etd_on(paths, machine, &["move", "--status", session]).await
}

/// Prints the progress until the move ends.
async fn follow(paths: &Paths, own: &str, machine: &str, session: &str) -> anyhow::Result<()> {
    let (mut printed, mut failures) = (0, 0);
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let p = match status(paths, own, machine, session).await {
            Ok(p) => p,
            Err(e) if failures >= 5 => return Err(e.context("the move goes on, but its state cannot be read")),
            Err(_) => {
                failures += 1;
                continue;
            }
        };
        failures = 0;
        let last = p.lines.len().saturating_sub(usize::from(p.state == "failed"));
        for line in p.lines.iter().take(last).skip(printed) {
            println!("{line}");
        }
        printed = printed.max(last);
        match p.state.as_str() {
            "running" => {}
            "done" => return Ok(()),
            _ => bail!("{}", p.lines.last().map_or("the move failed", String::as_str)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_stop_at_the_prompt() {
        let words = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert_eq!(flags_of("claude --model opus -r abc --effort=high fix --model haiku"), words("--model opus --effort high"));
        assert_eq!(flags_of("claude You work on --dangerously-skip-permissions"), words(""));
        let all = flags_of("claude --dangerously-skip-permissions --model claude-opus-5-6[1m] --permission-mode bypassPermissions");
        assert_eq!(all, words("--dangerously-skip-permissions --model claude-opus-5-6[1m] --permission-mode bypassPermissions"));
        assert_eq!(flags_elsewhere(&all), words("--model claude-opus-5-6[1m]"));
        assert_eq!(flags_elsewhere(&words("--permission-mode plan")), words("--permission-mode plan"));
    }

    /// Board #243.
    #[test]
    fn a_move_is_private_and_no_file_name_is_an_option() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (root, there) = (tmp.path().join("proj"), tmp.path().join("there"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&there).unwrap();
        git(&root, &["init", "-q"]).unwrap();
        let commit = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", "first"];
        git(&root, &commit).unwrap();
        let names = ["-v", "--checkpoint=1", "--checkpoint-action=exec=touch ran", "--to-command=touch ran", "a b"];
        for name in names {
            std::fs::write(root.join(name), name).unwrap();
        }
        // A conversation that others can read, with files beside it.
        let id = "14bbbb56-d376-4aeb-868a-1e3b09abb04e";
        let transcript = tmp.path().join("claude/x").join(format!("{id}.jsonl"));
        let beside = transcript.with_extension("").join("subagents");
        std::fs::create_dir_all(&beside).unwrap();
        std::fs::write(&transcript, "{}\n").unwrap();
        std::fs::write(beside.join("a.jsonl"), "{}\n").unwrap();

        let work = Work { claude_session: id.into(), root: root.clone(), ..Default::default() };
        let out = tmp.path().join("out-1");
        pack(&work, &transcript, &out.join("move-1")).unwrap();
        let folder = out.join("move-1");
        tar(&there, &["-xf", &folder.join("new.tar").display().to_string()]).unwrap();
        for name in names {
            assert_eq!(std::fs::read_to_string(there.join(name)).unwrap(), name);
        }
        assert!(!root.join("ran").exists() && !there.join("ran").exists());

        let taken = tmp.path().join("projects/y").join(format!("{id}.jsonl"));
        std::fs::create_dir_all(taken.parent().unwrap()).unwrap();
        put_conversation(&folder, &work, &there, &taken).unwrap();
        let beside = taken.with_extension("");
        for path in [&out, &folder, &taken, &beside, &beside.join("subagents"), &beside.join("subagents/a.jsonl")] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{}: {mode:o}", path.display());
        }
    }

    /// Board #262: origin gets the commits, or some of them, after `gather`.
    #[test]
    fn the_bundle_builds_on_what_the_target_was_asked_for() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, there) = (tmp.path().join("proj"), tmp.path().join("there"));
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"]).unwrap();
        let commit = |name: &str| {
            let words = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", name];
            git(&root, &words).unwrap();
            git_text(&root, &["rev-parse", "HEAD"]).unwrap()
        };
        let transcript = tmp.path().join("t.jsonl");
        std::fs::write(&transcript, "{\"type\":\"session-owner\",\"organizationUuid\":\"o\"}\n").unwrap();
        let cwd = root.display().to_string();
        let live = Live { agent: "claude", pid: 0, session_id: "s".into(), cwd: cwd.clone(), status: String::new(), transcript };
        let gathered = || gather("alpha", "fix", "1", &live).unwrap();
        let origin_has = |commit: &str| git(&root, &["update-ref", "refs/remotes/origin/main", commit]).unwrap();

        let first = commit("first");
        // No origin and one commit: the target must have it, and nothing is sent.
        let alone = gathered();
        assert_eq!((alone.bundle, &alone.base), (false, &vec![first.clone()]));
        origin_has(&first);
        git(tmp.path(), &["clone", "-q", &cwd, &there.display().to_string()]).unwrap();
        let (second, tip) = (commit("second"), commit("third"));
        for (n, fetched) in [&second, &tip].into_iter().enumerate() {
            origin_has(&first);
            let work = gathered();
            assert_eq!((work.bundle, &work.base), (true, &vec![first.clone()]));
            origin_has(fetched);
            let out = tmp.path().join(format!("out-{n}"));
            pack(&work, &live.transcript, &out).unwrap();
            // The target has `base`, and no more.
            let to = tmp.path().join(format!("there-{n}"));
            git(tmp.path(), &["clone", "-q", &there.display().to_string(), &to.display().to_string()]).unwrap();
            git(&to, &["fetch", "-q", &out.join("commits.bundle").display().to_string(), "+HEAD:refs/etd-move/1"]).unwrap();
            assert_eq!(git_text(&to, &["rev-parse", "refs/etd-move/1"]).unwrap(), tip);
        }
    }

    #[test]
    fn relocate_changes_the_field_and_not_the_text() {
        let text = concat!(
            r#"{"type":"user","message":"see \"cwd\":\"/a/etd\" in /a/etd","cwd":"/a/etd"}"#,
            "\n",
            r#"{"type":"assistant","cwd":"/a/etd/crates"}"#,
            "\n",
            r#"{"type":"user","cwd":"/a/etd-two"}"#,
            "\n",
            r#"{"type":"worktree-state","worktreeSession":{"worktreePath":"/a/etd"}}"#,
            "\n",
            r#"{"type":"mode"}"#,
            "\n",
        );
        let want = concat!(
            r#"{"type":"user","message":"see \"cwd\":\"/a/etd\" in /a/etd","cwd":"/b/x"}"#,
            "\n",
            r#"{"type":"assistant","cwd":"/b/x/crates"}"#,
            "\n",
            r#"{"type":"user","cwd":"/a/etd-two"}"#,
            "\n",
            r#"{"type":"mode"}"#,
            "\n",
        );
        assert_eq!(relocate(text, Path::new("/a/etd"), Path::new("/b/x")).unwrap(), want);
    }

    #[test]
    fn an_answer_counts_only_after_the_prompt() {
        let old = r#"{"type":"assistant","message":{}}"#;
        let ask = r#"{"type":"user","message":{"content":"moved (etd move 12)"}}"#;
        let error = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"content":[{"type":"text","text":"Usage limit"}]}}"#;
        let marker = "(etd move 12)";
        assert_eq!(answer_after(old, marker), None);
        assert_eq!(answer_after(&[old, ask].join("\n"), marker), None);
        assert_eq!(answer_after(&[ask, error].join("\n"), marker), Some(Err("Usage limit".into())));
        assert_eq!(answer_after(&[ask, error, old].join("\n"), marker), Some(Ok(())));
    }

    #[test]
    fn the_last_owner_of_a_transcript() {
        let line = |org: &str| format!(r#"{{"type":"session-owner","accountUuid":"a","organizationUuid":"{org}","via":"login"}}"#);
        assert_eq!(org_of(&[line("one"), line("two"), "{}".into()].join("\n")).as_deref(), Some("two"));
        assert_eq!(org_of("{}"), None);
    }
}
