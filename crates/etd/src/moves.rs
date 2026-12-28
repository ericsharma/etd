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
//!    Until this passes the source is not touched. The repository there is
//!    a checkout of the same origin (`~/<project>` first, then deeper, as
//!    `~/work/<project>`), or the folder that `--repo` names. `etd move
//!    --dry-run` runs the checks of both machines (`plan` there, which goes on
//!    after a problem) and stops here.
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
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, ensure, Context};
use et_proto::board::{session_ok, Caller, Change, Op, Reply, Status, Who};
use et_proto::private;
use et_proto::repos::origin_id;
use et_proto::{Request, Response};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::watch;

use crate::config::{self, Paths};
use crate::files::FREE_MARGIN;
use crate::group::run_until;
use crate::logbook::claude::{Claude, Live, Reader};
use crate::ops::sh_word;
use crate::retention::{self, DAY};
use crate::tmux::Env;
use crate::{board, files, local, logbook, mm, repos};

pub const USAGE: &str = "\
usage:
  etd move [--repo <folder>] [<machine>/]<session> <machine>
                               a Claude Code session goes on on another machine, in a new
                               worktree there, after its current turn; the files here stay.
                               There it goes to a checkout of the same origin (~/<name> first,
                               also deeper, as ~/work/<name>), or to the --repo folder
  etd move --dry-run [--repo <folder>] [<machine>/]<session> <machine>
                               checks both machines and says what a move would do; stops
                               nothing and sends nothing
  etd move --start [--dry-run] [--repo <folder>] [<machine>/]<session> <machine>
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
/// How long claude may take to say who is logged in.
const LOGIN: Duration = Duration::from_secs(30);
/// How long a failed move tries to reach the target again.
const REACH: Duration = Duration::from_secs(60);
/// One step on another machine: `Exec` ends it after 120 s.
const STEP: Duration = Duration::from_secs(130);
/// One command of a step: less than an `Exec`, so that the step says why.
const COMMAND: Duration = Duration::from_secs(100);
/// One command that packs what moves: on the source, where no `Exec` waits.
const PACK: Duration = Duration::from_secs(10 * 60);
/// From SIGTERM to SIGKILL for a command past its time: less than what `Exec`
/// gives a step.
const GRACE: Duration = Duration::from_secs(2);
/// The longest `work.json` for `check`, where it is one argument of a shell
/// (Linux takes 128 KiB).
const WORDS: usize = 100_000;
/// No move takes this long: what is left of one after it is of no use.
const ABANDONED: u64 = DAY;
/// How long `etd move --status` knows a move that is over.
const REMEMBERED: u64 = 30 * DAY;
/// How deep in the home folder the target looks for a checkout (`~/src/o/app`).
const NESTED: usize = 3;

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
    /// `origin_id` of the repository's origin: the target looks for a
    /// checkout of it. None: it has none.
    #[serde(default)]
    origin: Option<String>,
    /// The repository on the target that the move names (`--repo`): absolute,
    /// or in its home folder.
    #[serde(default)]
    repo: Option<PathBuf>,
    claude_session: String,
    /// The Claude organization the transcript belongs to.
    org: Option<String>,
    /// The worktree on the source, and claude's folder inside it.
    root: PathBuf,
    inside: PathBuf,
    /// Other names of `root` in the transcript, through a symlink.
    #[serde(default)]
    aliases: Vec<PathBuf>,
    /// Empty: a detached HEAD.
    branch: String,
    tip: String,
    /// Commits the target must have: what the bundle builds on.
    base: Vec<String>,
    /// There are commits that origin does not have.
    bundle: bool,
    /// Options of claude that go along.
    flags: Vec<String>,
    /// Bytes of the worktree, the commits origin does not have, and the
    /// conversation with the files beside it.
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
    /// The conversations that were in the transcript's folder before this move.
    #[serde(default)]
    others: BTreeSet<String>,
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
    /// The repository there. None: an etd before `--repo`, which took `~/<project>`.
    #[serde(default)]
    repo: Option<PathBuf>,
}

/// All that step 1 finds on the target, for `etd move --dry-run`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Inspection {
    repo: Option<PathBuf>,
    /// Another account there; None: no login there.
    fork: Option<bool>,
    /// Bytes free on its disk, and what the move needs there.
    free: u64,
    need: u64,
    /// What `take` would make.
    notes: Vec<String>,
    /// Each reason why the session may not come.
    problems: Vec<String>,
}

/// What `etd move --dry-run` found.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub session: String,
    pub to: String,
    /// Nothing stops the move.
    pub ready: bool,
    /// What the move would do, each problem, and last what that means.
    pub lines: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Running {
    runs: bool,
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

/// The id in `name`: 16 hex digits, and perhaps ` (2)` (`files::claim`).
fn id_of(name: &str) -> Option<&str> {
    let id = name.split_once(" (").map_or(name, |(id, _)| id);
    (id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

/// Removes what is left of moves whose other machine was never reached again
/// (`out-<id>`, `move-<id>`: they hold the conversation; `in-<id>.json`), and
/// how far old moves were: how many (retention.rs). The worktree, the branch
/// and the transcript on either machine stay: a session may use them.
pub fn clean(paths: &Paths, now: u64) -> anyhow::Result<usize> {
    let mut removed = 0;
    for (name, path) in retention::entries(&dir(paths)) {
        let folder = name.strip_prefix("out-").or_else(|| name.strip_prefix("move-")).is_some_and(|id| id_of(id).is_some());
        let record = name.strip_prefix("in-").and_then(|n| n.strip_suffix(".json")).and_then(id_of);
        if folder {
            if retention::untouched(&path, ABANDONED, now) {
                removed += usize::from(retention::remove(&path)?);
            }
        } else if let Some(id) = record {
            // A step that still runs holds the lock.
            if retention::untouched(&path, ABANDONED, now) {
                if let Some(_lock) = config::FileLock::try_take(&path)? {
                    forget(paths, id)?;
                    removed += 1;
                }
            }
        } else if let Some(session) = name.strip_suffix(".json") {
            if retention::untouched(&path, REMEMBERED, now) && progress(paths, session).map_or(true, |p| p.state != "running") {
                removed += usize::from(retention::remove(&path)?);
                retention::remove(&path.with_extension("lock"))?;
            }
        }
    }
    Ok(removed)
}

// ---- commands ----

/// True once this process got SIGTERM: `Exec` ends a step past its time so.
/// Each command has a process group of its own, so the step must end it.
fn stopping() -> &'static watch::Sender<bool> {
    static STOPPING: OnceLock<watch::Sender<bool>> = OnceLock::new();
    STOPPING.get_or_init(|| watch::Sender::new(false))
}

async fn stopped() {
    let _ = stopping().subscribe().wait_for(|stop| *stop).await;
}

/// `program` in `env`, and no other environment.
fn command(env: &Env, program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env_clear().envs(env).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    command
}

/// Runs `command`, called `what`. After `limit` it and all it started are
/// stopped, and at once when this process is.
async fn run(command: &mut Command, what: &str, limit: Duration) -> anyhow::Result<Output> {
    let stop = async {
        tokio::select! {
            () = tokio::time::sleep(limit) => {}
            () = stopped() => {}
        }
    };
    let out = run_until(command, stop, GRACE).await.with_context(|| format!("run {what}"))?;
    out.with_context(|| match *stopping().borrow() {
        true => format!("{what} was stopped"),
        false => format!("{what} took more than {} s", limit.as_secs()),
    })
}

/// git in `dir`: what it printed, or git's reason.
async fn git<A: AsRef<OsStr>>(env: &Env, dir: &Path, args: impl IntoIterator<Item = A>) -> anyhow::Result<Vec<u8>> {
    git_within(env, dir, args, COMMAND).await
}

async fn git_within<A: AsRef<OsStr>>(env: &Env, dir: &Path, args: impl IntoIterator<Item = A>, limit: Duration) -> anyhow::Result<Vec<u8>> {
    let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_os_string()).collect();
    let what = format!("git {}", args.first().map(|a| a.to_string_lossy()).unwrap_or_default());
    let mut command = repos::git_command(env, dir);
    command.args(&args).env("GIT_REFLOG_ACTION", "etd move");
    let out = run(&mut command, &what, limit).await?;
    if !out.status.success() {
        bail!("{what}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

async fn git_text<A: AsRef<OsStr>>(env: &Env, dir: &Path, args: impl IntoIterator<Item = A>) -> anyhow::Result<String> {
    Ok(String::from_utf8_lossy(&git(env, dir, args).await?).trim().to_string())
}

/// The path that git prints, whatever bytes it has.
async fn git_path(env: &Env, dir: &Path, args: &[&str]) -> anyhow::Result<PathBuf> {
    let mut path = git(env, dir, args).await?;
    path.truncate(path.trim_ascii_end().len());
    Ok(OsString::from_vec(path).into())
}

// ---- git ----

/// New files that git does not ignore, relative to `root`, each ended by NUL.
async fn new_files(env: &Env, root: &Path) -> anyhow::Result<Vec<u8>> {
    git(env, root, ["ls-files", "--others", "--exclude-standard", "-z"]).await
}

fn sizes(root: &Path, list: &[u8]) -> u64 {
    let path = |name: &[u8]| root.join(OsStr::from_bytes(name));
    list.split(|b| *b == 0).filter(|n| !n.is_empty()).filter_map(|n| std::fs::symlink_metadata(path(n)).ok()).map(|m| m.len()).sum()
}

/// A merge or a rebase half way cannot be sent as patches.
async fn half_way(env: &Env, root: &Path) -> anyhow::Result<()> {
    for name in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "rebase-merge", "rebase-apply"] {
        let path = root.join(git_path(env, root, &["rev-parse", "--git-path", name]).await?);
        ensure!(!path.exists(), "{} has a merge or rebase half way ({name}); finish it first", root.display());
    }
    ensure!(git(env, root, ["ls-files", "--unmerged"]).await?.is_empty(), "{} has merge conflicts; solve them first", root.display());
    Ok(())
}

/// The first submodule in which something is not in the commit that `root`
/// names: a patch of `root` does not hold it, so it would not come along.
async fn dirty_submodule(env: &Env, root: &Path) -> anyhow::Result<Option<String>> {
    // `1 .M SCMU <3 modes> <2 hashes> <path>`: another commit, changed files, new files.
    let status = git_text(env, root, ["status", "--porcelain=v2", "--ignore-submodules=none"]).await?;
    Ok(status.lines().find_map(|line| {
        let fields: Vec<&str> = line.splitn(9, ' ').collect();
        let [kind, _, sub, .., path] = fields[..] else { return None };
        (matches!(kind, "1" | "2") && sub.starts_with('S') && sub.contains(['C', 'M', 'U'])).then(|| path.to_string())
    }))
}

/// A commit among `sent` whose parents this shallow clone does not have: the
/// target could not take it.
async fn cut_commit(env: &Env, root: &Path, sent: &[&str]) -> anyhow::Result<Option<String>> {
    let file = root.join(git_path(env, root, &["rev-parse", "--git-path", "shallow"]).await?);
    let Ok(cut) = std::fs::read_to_string(file) else { return Ok(None) };
    let sent: BTreeSet<&str> = sent.iter().copied().collect();
    Ok(cut.lines().find(|c| sent.contains(c)).map(String::from))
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

/// Claude's conversation `session` of this machine, for claude started in
/// `dir`: it looks for one by its folder. The newest copy goes there, with
/// what is beside it; the others stay under another name. The folder it was
/// in; None: `dir`.
pub(crate) fn conversation_to(env: &Env, session: &str, dir: &Path) -> anyhow::Result<Option<PathBuf>> {
    let dir = dir.canonicalize()?;
    let projects = claude_dir(env)?.join("projects");
    let name = format!("{session}.jsonl");
    let new = projects.join(project_folder(&dir)).join(&name);
    let copies = retention::entries(&projects).map(|(_, p)| p.join(&name));
    let mut copies: Vec<_> = copies.filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p))).collect();
    copies.sort();
    let (_, newest) = copies.last().context("no such conversation here")?;
    if *newest == new {
        return Ok(None);
    }
    let text = std::fs::read_to_string(newest)?;
    let cwd = |line: &str| Some(PathBuf::from(serde_json::from_str::<serde_json::Value>(line).ok()?.get("cwd")?.as_str()?));
    let before = text.lines().find_map(cwd).context("a conversation with no folder")?;
    let text = relocate(&text, &[&before], &dir)?;
    let beside = newest.with_extension("");
    for file in et_proto::files::walk(&beside).unwrap_or_default() {
        let to = new.with_extension("").join(file.strip_prefix(&beside)?);
        private::make_dir(to.parent().context("no folder")?)?;
        std::fs::copy(&file, to)?;
    }
    let other_name = |old: &Path| std::fs::rename(old, old.with_extension(format!("jsonl.before-{}", config::now_secs())));
    private::make_dir(new.parent().context("no folder")?)?;
    if new.exists() {
        other_name(&new)?;
    }
    private::write(&new, text.as_bytes())?;
    for (_, old) in copies.iter().filter(|(_, old)| *old != new) {
        other_name(old)?;
    }
    Ok(Some(before))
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
/// where a word ends, so this stops at the first word that is no option and no
/// value of one known here: a prompt that talks about options sets none.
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
            // Without an id, claude asks for one.
            "--resume" | "-r" if value.is_none() && words.peek().is_some_and(|w| w.starts_with('-')) => {}
            "--resume" | "-r" | "--session-id" | "--model" | "--effort" | "--permission-mode" => {
                let Some(value) = value.or_else(|| words.next().map(String::from)) else { break };
                let safe = !value.starts_with('-') && value.chars().all(|c| c.is_ascii_alphanumeric() || "._-[]".contains(c));
                if keep && safe {
                    out.extend([name.to_string(), value]);
                }
            }
            // Options that stay here. Their value is one word; of more, the
            // next one ends this.
            "--agent" | "--settings" | "--setting-sources" | "--mcp-config" | "--add-dir" | "--plugin-dir" | "--fallback-model"
            | "--name" | "-n" | "--debug-file"
                if value.is_none() =>
            {
                words.next();
            }
            // Another option: it can have a value only if a plain word follows.
            _ if name.starts_with('-') && (value.is_some() || words.peek().is_none_or(|w| w.starts_with('-'))) => {}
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
    let mut line = format!("cd {} && exec claude --resume {id}", sh_word(&dir.display().to_string()));
    for word in flags.iter().map(String::as_str).chain(prompt) {
        line.push(' ');
        line.push_str(&sh_word(word));
    }
    line
}

/// The organization of the last account that wrote to the transcript.
fn org_of(transcript: &str) -> Option<String> {
    let json = crate::logbook::jsonl::from_the_end(transcript.as_bytes(), "session-owner").next()?;
    Some(json.get("organizationUuid")?.as_str()?.to_string())
}

/// `claude auth status` here: `None` if nobody is logged in, else the
/// organization, when claude says it.
async fn login(env: &Env) -> anyhow::Result<Option<Option<String>>> {
    let out = run(command(env, "claude").args(["auth", "status"]), "claude (is Claude Code installed?)", LOGIN).await?;
    let text = String::from_utf8_lossy(&out.stdout);
    let json: serde_json::Value = text.find('{').and_then(|at| serde_json::from_str(&text[at..]).ok()).unwrap_or_default();
    if json.get("loggedIn").and_then(|v| v.as_bool()) != Some(true) {
        return Ok(None);
    }
    Ok(Some(json.get("orgId").and_then(|v| v.as_str()).map(String::from)))
}

/// The other names that folders of `transcript` have for `root`: claude keeps
/// `cwd` as its shell had it, through a symlink too (`/tmp` on macOS).
fn aliases(transcript: &str, cwd: &str, root: &Path) -> Vec<PathBuf> {
    // Inside a JSON string the quotes are escaped, so this finds only the field.
    let fields = transcript.split(r#""cwd":""#).skip(1).filter_map(|rest| rest.split_once('"').map(|(cwd, _)| cwd));
    let folders: BTreeSet<&str> = fields.chain([cwd]).filter(|c| !c.contains('\\')).collect();
    let mut out = BTreeSet::new();
    for folder in folders.into_iter().map(Path::new).filter(|f| !f.starts_with(root)) {
        let Some(rest) = folder.canonicalize().ok().and_then(|f| f.strip_prefix(root).ok().map(Path::to_path_buf)) else { continue };
        // `/link/crates` is `<root>/crates`: `/link` is `root`.
        if folder.ends_with(&rest) || rest.as_os_str().is_empty() {
            out.extend(folder.ancestors().nth(rest.components().count()).map(Path::to_path_buf));
        }
    }
    out.into_iter().collect()
}

/// The transcript for its new place: `cwd` in one of `roots` becomes `cwd` in `dir`.
/// Lines that name a worktree claude switched to go: they would send it to a
/// folder of the source. The text of the conversation stays as it is.
fn relocate(transcript: &str, roots: &[&Path], dir: &Path) -> anyhow::Result<String> {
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
        let inside = |cwd: &Path| roots.iter().find_map(|root| Some(cwd.strip_prefix(root).ok()?.to_path_buf()));
        match known.and_then(|l| l.cwd).and_then(|cwd| Some((inside(&cwd)?, cwd))) {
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

/// What a transcript says after the prompt that holds `marker`. A look reads
/// only what was written since the one before.
struct Answers {
    marker: String,
    file: PathBuf,
    /// Where the lines end that were read.
    at: u64,
    asked: bool,
    /// The last thing claude said: an answer, or the API's error.
    said: Option<Result<(), String>>,
}

impl Answers {
    fn new(marker: String) -> Self {
        Self { marker, file: PathBuf::new(), at: 0, asked: false, said: None }
    }

    /// Reads on in `file`. `None`: no answer yet.
    fn look(&mut self, file: &Path) -> std::io::Result<Option<&Result<(), String>>> {
        let mut open = std::fs::File::open(file)?;
        if file != self.file || open.metadata()?.len() < self.at {
            // Another transcript, or one that was written again.
            *self = Self { file: file.to_path_buf(), ..Self::new(std::mem::take(&mut self.marker)) };
        }
        open.seek(SeekFrom::Start(self.at))?;
        let mut new = Vec::new();
        open.read_to_end(&mut new)?;
        // A line that claude is still writing is for the next look.
        let end = new.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
        self.at += end as u64;
        for line in String::from_utf8_lossy(&new[..end]).lines() {
            self.line(line);
        }
        Ok(self.said.as_ref())
    }

    fn line(&mut self, line: &str) {
        // Most of a transcript is from before the prompt: not parsed.
        if self.said == Some(Ok(())) || !self.asked && !line.contains(&self.marker) {
            return;
        }
        let Ok(json) = serde_json::from_str::<serde_json::Value>(line) else { return };
        match json.get("type").and_then(|t| t.as_str()) {
            Some("user") => self.asked = true,
            Some("assistant") if self.asked => {
                self.said = Some(if json.get("isApiErrorMessage").and_then(|v| v.as_bool()) == Some(true) {
                    Err(json.pointer("/message/content/0/text").and_then(|t| t.as_str()).unwrap_or("an API error").to_string())
                } else {
                    Ok(())
                });
            }
            _ => {}
        }
    }
}

// ---- asking the machines ----

async fn ask(paths: &Paths, request: &Request) -> anyhow::Result<UnixStream> {
    let socket = local::socket_path(paths);
    let mut stream = UnixStream::connect(&socket).await.with_context(|| format!("etd is not running here ({})", socket.display()))?;
    local::send(&mut stream, request).await?;
    Ok(stream)
}

/// The script that runs `etd <words>`: the etd on the PATH, else the one that
/// runs the script (`ops::exec`; E.T. for Mac has its etd inside the app).
fn etd_script(words: &[&str]) -> String {
    let words: Vec<String> = words.iter().map(|w| sh_word(w)).collect();
    format!("etd=etd; command -v etd >/dev/null 2>&1 || etd=${{ETD_EXE:-etd}}\n\"$etd\" {}", words.join(" "))
}

/// Runs an `etd …` command on the machine `host`; returns the JSON it printed last.
async fn etd_on<T: DeserializeOwned>(paths: &Paths, host: &str, words: &[&str]) -> anyhow::Result<T> {
    let script = etd_script(words);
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

/// `work` as one word of a step on `to`.
fn work_word(to: &str, work: &Work) -> anyhow::Result<String> {
    let work = serde_json::to_string(work)?;
    ensure!(work.len() < WORDS, "too much to ask {to} about ({} bytes): push the branch first", work.len());
    Ok(work)
}

/// Step 1 on `to`: may `work` come there?
async fn check_on(paths: &Paths, to: &str, work: &Work) -> anyhow::Result<Checked> {
    etd_on(paths, to, &["move-in", "check", &work_word(to, work)?]).await
}

/// `move-in plan` on `to`. An etd there without it: its `check`.
async fn plan_on(paths: &Paths, to: &str, work: &Work) -> anyhow::Result<Inspection> {
    match etd_on(paths, to, &["move-in", "plan", &work_word(to, work)?]).await {
        Err(e) if format!("{e:#}").contains("usage:") => {}
        answer => return answer,
    }
    let checked = check_on(paths, to, work).await?;
    ensure!(work.repo.is_none() || checked.repo.is_some(), "etd on {to} is too old for --repo; update it");
    let older = "its etd is older and says no more; update it for the rest".to_string();
    Ok(Inspection { fork: Some(checked.fork), notes: vec![older], ..Default::default() })
}

/// Sends the folder `dir` to `to`; returns its path there.
async fn send_folder(paths: &Paths, dir: &Path, to: &str) -> anyhow::Result<String> {
    let path = dir.to_str().with_context(|| format!("{} has a name that is not UTF-8", dir.display()))?;
    let request = Request::Send { paths: vec![path.to_string()], to: to.to_string(), session: None };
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

/// `stops`: why it may not move. An error for the first.
fn none(stops: Vec<String>) -> anyhow::Result<()> {
    match stops.is_empty() {
        true => Ok(()),
        false => bail!("{}", stops.join("; ")),
    }
}

/// `repo`: the repository on the target (`--repo`).
async fn look(env: &Env, from: &str, session: &str, id: &str, repo: Option<&Path>) -> anyhow::Result<Source> {
    let (source, stops) = look_all(env, from, session, id, repo).await?;
    none(stops)?;
    Ok(source)
}

/// [`look`], and why it may not move.
async fn look_all(env: &Env, from: &str, session: &str, id: &str, repo: Option<&Path>) -> anyhow::Result<(Source, Vec<String>)> {
    let live = claude_in(env, session)
        .await?
        .with_context(|| format!("no Claude Code with a conversation runs in {session} (only Claude Code sessions move)"))?;
    let (work, stops) = gather_all(env, from, session, id, &live).await?;
    let out = run(command(env, "ps").args(["-o", "args=", "-p", &live.pid.to_string()]), "ps", COMMAND).await?;
    let flags = flags_of(String::from_utf8_lossy(&out.stdout).trim());
    let work = Work { flags: flags_elsewhere(&flags), repo: repo.map(Path::to_path_buf), ..work };
    Ok((Source { work, live, flags }, stops))
}

async fn gather(env: &Env, from: &str, session: &str, id: &str, live: &Live) -> anyhow::Result<Work> {
    let (work, stops) = gather_all(env, from, session, id, live).await?;
    none(stops)?;
    Ok(work)
}

/// [`gather`], and why it may not move.
async fn gather_all(env: &Env, from: &str, session: &str, id: &str, live: &Live) -> anyhow::Result<(Work, Vec<String>)> {
    let cwd = Path::new(&live.cwd);
    let root =
        git_path(env, cwd, &["rev-parse", "--show-toplevel"]).await.with_context(|| format!("{} is not in a git repository", live.cwd))?;
    let mut stops = Vec::new();
    if let Err(e) = half_way(env, &root).await {
        stops.push(format!("{e:#}"));
    }
    if let Some(path) = dirty_submodule(env, &root).await? {
        stops.push(format!(
            "the submodule {path} in {} has changes of its own, which do not move; commit them in both first",
            root.display()
        ));
    }
    let project = board::project_of(&root);
    let tip = git_text(env, &root, ["rev-parse", "--verify", "HEAD"]).await.context("the repository has no commit yet")?;
    // `-<commit>`: what origin has and the new commits build on.
    let list = git_text(env, &root, ["rev-list", "--boundary", "HEAD", "--not", "--remotes=origin"]).await?;
    let mut base: Vec<String> = list.lines().filter_map(|l| l.strip_prefix('-')).map(String::from).collect();
    let mut sent: Vec<&str> = list.lines().filter(|l| !l.starts_with('-')).collect();
    if sent.is_empty() {
        base = vec![tip.clone()];
    } else if base.is_empty() {
        // No origin: the same repository starts with the same commit.
        base = git_text(env, &root, ["rev-list", "--max-parents=0", "HEAD"]).await?.lines().map(String::from).collect();
        sent.retain(|c| !base.iter().any(|b| b == c));
        // One commit is all there is: the target has it.
        if base.contains(&tip) {
            sent.clear();
        }
    } else if base.len() > 1 {
        // The newest of them are enough, and a long branch has many.
        let words = ["merge-base", "--independent"].into_iter().chain(base.iter().map(String::as_str));
        base = git_text(env, &root, words).await?.lines().map(String::from).collect();
    }
    let bundle = !sent.is_empty();
    if let Some(commit) = cut_commit(env, &root, &sent).await? {
        stops.push(format!(
            "{} is a shallow clone without the commits before {}, which origin does not have; `git fetch --unshallow` first",
            root.display(),
            commit.get(..9).unwrap_or(&commit)
        ));
    }
    let transcript = std::fs::read(&live.transcript).with_context(|| live.transcript.display().to_string())?;
    let transcript = String::from_utf8_lossy(&transcript);
    let org = match org_of(&transcript) {
        Some(org) => Some(org),
        None => login(env).await.ok().flatten().flatten(),
    };
    let mut size = sizes(&root, &git(env, &root, ["ls-files", "-z"]).await?) + sizes(&root, &new_files(env, &root).await?);
    size += transcript.len() as u64 + beside(&live.transcript);
    if bundle {
        let words = ["rev-list", "--disk-usage", "--objects", "HEAD", "--not"].into_iter().chain(base.iter().map(String::as_str));
        // An older git has no `--disk-usage`.
        size += git_text(env, &root, words).await.ok().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
    }
    let work = Work {
        id: id.to_string(),
        from: from.to_string(),
        session: session.to_string(),
        project,
        origin: origin_of(env, &root).await,
        repo: None,
        claude_session: live.session_id.clone(),
        org,
        inside: cwd.canonicalize()?.strip_prefix(&root).unwrap_or(Path::new("")).to_path_buf(),
        aliases: aliases(&transcript, &live.cwd, &root),
        branch: git_text(env, &root, ["symbolic-ref", "--quiet", "--short", "HEAD"]).await.unwrap_or_default(),
        root,
        tip,
        base,
        bundle,
        flags: Vec::new(),
        size,
    };
    Ok((work, stops))
}

/// `origin_id` of the origin of the checkout `dir`. None: it has none.
async fn origin_of(env: &Env, dir: &Path) -> Option<String> {
    origin_id(&git_text(env, dir, ["config", "--get", "remote.origin.url"]).await.ok()?)
}

/// Bytes of the long tool results and subagents next to a transcript.
fn beside(transcript: &Path) -> u64 {
    let files = et_proto::files::walk(&transcript.with_extension("")).unwrap_or_default();
    files.iter().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum()
}

/// Writes what moves into the new folder `dir`, which only this user can
/// open: the conversation is in it.
async fn pack(env: &Env, work: &Work, transcript: &Path, dir: &Path) -> anyhow::Result<()> {
    private::make_dir(dir)?;
    let root = &work.root;
    if work.bundle {
        let file = dir.join("commits.bundle");
        // Not `--remotes=origin`: a fetch may have moved it since `gather`,
        // and `base` is what the target has.
        let words = ["bundle", "create", "--quiet"].map(OsStr::new).into_iter().chain([file.as_os_str()]);
        let words = words.chain(["HEAD", "--not"].map(OsStr::new)).chain(work.base.iter().map(OsStr::new));
        git_within(env, root, words, PACK).await?;
    }
    // Plain patches, whatever the user's diff settings are.
    let plain =
        ["--binary", "--full-index", "--no-renames", "--no-color", "--no-ext-diff", "--no-textconv", "--src-prefix=a/", "--dst-prefix=b/"];
    for (name, more) in [("staged.patch", &["--cached", "HEAD"][..]), ("unstaged.patch", &[])] {
        let diff = git_within(env, root, [&["diff"], &plain[..], more].concat(), PACK).await?;
        std::fs::write(dir.join(name), diff)?;
    }
    let new = new_files(env, root).await?;
    if !new.is_empty() {
        let list = dir.join("new.list");
        // `./` before each name, so that none is an option of tar (`--checkpoint-action=…`).
        let names = new.split_inclusive(|b| *b == 0).flat_map(|name| [b"./", name].concat());
        std::fs::write(&list, names.collect::<Vec<u8>>())?;
        let mut tar = tar(env, root);
        tar.arg("-cf").arg(dir.join("new.tar")).args(["--null", "-T"]).arg(&list);
        run_tar(&mut tar, PACK).await?;
        std::fs::remove_file(list)?;
    }
    std::fs::copy(transcript, dir.join("transcript.jsonl")).context("copy the transcript")?;
    // Long tool results and subagents, next to the transcript.
    if transcript.with_extension("").is_dir() {
        let mut tar = tar(env, transcript.parent().context("no folder")?);
        tar.arg("-cf").arg(dir.join("beside.tar")).arg(&work.claude_session);
        run_tar(&mut tar, PACK).await?;
    }
    config::write_json(&dir.join("work.json"), work)
}

fn tar(env: &Env, dir: &Path) -> Command {
    let mut tar = command(env, "tar");
    // COPYFILE_DISABLE: no `._` files from macOS.
    tar.current_dir(dir).env("COPYFILE_DISABLE", "1");
    tar
}

/// Extracts `archive` into `dir` for this user only, whatever modes it has.
async fn untar_private(env: &Env, dir: &Path, archive: &Path) -> anyhow::Result<()> {
    let mut tar = tar(env, dir);
    tar.arg("--no-same-permissions").arg("-xf").arg(archive);
    // SAFETY: umask is async-signal-safe and touches no memory.
    unsafe {
        tar.pre_exec(|| {
            libc::umask(0o077);
            Ok(())
        })
    };
    run_tar(&mut tar, COMMAND).await
}

async fn run_tar(tar: &mut Command, limit: Duration) -> anyhow::Result<()> {
    let out = run(tar, "tar", limit).await?;
    ensure!(out.status.success(), "tar: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// Ends the manymux session `name` here, and waits until it is gone.
async fn end_session(env: &Env, name: &str) -> anyhow::Result<()> {
    let out = run(command(env, "/bin/sh").args(["-c", &board::end_script(name)]), "mm kill", COMMAND).await?;
    ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout).trim());
    Ok(())
}

/// The login shell that runs `line` in a new session, and the line for it.
/// `line` is for sh: a shell with a language of its own (fish, nu) gets sh in
/// its place, with what its profile set for claude.
fn login_shell(env: &Env, line: &str) -> (String, String) {
    let shell = env.get("SHELL").filter(|s| !s.is_empty()).map_or("/bin/sh", String::as_str);
    let name = Path::new(shell).file_name().and_then(|n| n.to_str()).unwrap_or_default();
    if !matches!(name, "fish" | "nu" | "csh" | "tcsh" | "elvish" | "xonsh" | "pwsh") {
        return (shell.to_string(), line.to_string());
    }
    let set = ["PATH", "CLAUDE_CONFIG_DIR"].iter().filter_map(|name| Some(format!("export {name}={}; ", sh_word(env.get(*name)?))));
    ("/bin/sh".into(), set.collect::<String>() + line)
}

/// Starts `line` in the new manymux session `name` here, in a login shell.
async fn start_session(env: &Env, name: &str, line: &str) -> anyhow::Result<()> {
    let (shell, line) = login_shell(env, line);
    let mm = mm::mm_path(env).context("manymux (mm) is not installed")?;
    let mut new = command(env, mm);
    new.args(["new", "-d", "-n", name, "local", &shell, "-lc", &line]);
    let out = run(&mut new, "mm new", COMMAND).await?;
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
    /// The repository there that the move names (`--repo`).
    repo: Option<PathBuf>,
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
        let source = look(&self.env, &from, &session, id, self.repo.as_deref()).await?;
        let mut notes = Vec::new();
        let tasks = board_tasks(self.paths, &session, &mut notes).await;
        notes.into_iter().for_each(|note| self.say(note));
        let tasks = tasks?;
        let checked = check_on(self.paths, &to, &source.work).await?;
        ensure!(source.work.repo.is_none() || checked.repo.is_some(), "etd on {to} is too old for --repo; update it");
        let repo = checked.repo.map_or_else(|| format!("~/{}", source.work.project), |r| r.display().to_string());
        self.say(format!("{to} can take it: it has {repo}, a Claude login and enough disk"));
        if checked.fork {
            self.say(format!("{to} has another Claude account: there it is a copy with a new id"));
        }
        if source.flags != source.work.flags {
            self.say(format!("{to} asks for permissions again: skipping them was allowed for {from}"));
        }
        let source = self.wait_for_the_turn(&from, &session, id, source).await?;

        end_session(&self.env, &session).await.with_context(|| format!("{session} was not ended; it stays on {from}"))?;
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
        look(&self.env, from, session, id, first.work.repo.as_deref()).await
    }

    /// Everything after the session stopped, up to claude's answer on `to`.
    async fn send(&mut self, source: &Source, id: &str, to: &str) -> anyhow::Result<Taken> {
        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        while alive(source.live.pid) {
            ensure!(tokio::time::Instant::now() < end, "claude (pid {}) still runs", source.live.pid);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Now nothing here writes to the worktree or the transcript.
        let gathered = gather(&self.env, &source.work.from, &source.work.session, id, &source.live).await?;
        let work = Work { flags: source.work.flags.clone(), repo: source.work.repo.clone(), ..gathered };
        check_on(self.paths, to, &work).await?;
        let dir = self.outbox(id).join(format!("move-{id}"));
        pack(&self.env, &work, &source.live.transcript, &dir).await?;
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
        Some(match start_session(&self.env, session, &command).await {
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

/// The Board: the tasks of `session`, which follow it. An error: the session
/// may not move. What to tell goes to `notes`.
async fn board_tasks(paths: &Paths, session: &str, notes: &mut Vec<String>) -> anyhow::Result<Vec<u32>> {
    if board::hub(paths).is_none() {
        return Ok(Vec::new());
    }
    let reply = match board::ask_as(paths, agent(session), Op::Overview).await {
        Ok(reply) => reply,
        Err(e) => {
            notes.push(format!("the Board did not answer, so its tasks stay as they are: {e:#}"));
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
    if let Ok(Reply::Tasks { tasks }) = board::ask_as(paths, agent(session), Op::List { all: false, for_: None, project: None }).await {
        if let Some(t) = tasks.iter().find(|t| t.parent.as_ref().is_some_and(|p| p.by == me && !p.ended)) {
            bail!("{session} waits for its child agent #{}; move it after that", t.id);
        }
    }
    Ok(doing.iter().map(|t| t.id).collect())
}

/// `etd move --dry-run`: the checks of both machines, and what a move would
/// do. Stops nothing and sends nothing; the target fetches from origin at most.
async fn dry_run(paths: &Paths, session: &str, to: &str, repo: Option<&str>) -> anyhow::Result<Plan> {
    ensure!(session_ok(session), "{session}: not a session name etd can move");
    let me = config::load_or_create_key(&paths.key())?.public();
    let from = board::own_name(paths, me)?;
    ensure!(from != to, "{session} is on {to} already");
    let env = env();
    let mut plan = Plan { session: session.into(), to: to.into(), ready: false, lines: Vec::new() };
    let mut problems = Vec::new();
    match look_all(&env, &from, session, "", repo.map(Path::new)).await {
        Ok((source, stops)) => {
            problems.extend(stops);
            plan.lines.extend(sent(&env, &source, &from, to));
            match board_tasks(paths, session, &mut plan.lines).await {
                Ok(tasks) if !tasks.is_empty() => {
                    let tasks: Vec<String> = tasks.iter().map(|t| format!("#{t}")).collect();
                    plan.lines.push(format!("its tasks on the Board follow it: {}", tasks.join(", ")));
                }
                Ok(_) => {}
                Err(e) => problems.push(format!("{e:#}")),
            }
            match plan_on(paths, to, &source.work).await {
                Ok(found) => {
                    plan.lines.extend(there(to, &found));
                    problems.extend(found.problems);
                }
                Err(e) => problems.push(format!("{e:#}")),
            }
        }
        Err(e) => problems.push(format!("{e:#}")),
    }
    plan.ready = problems.is_empty();
    plan.lines.extend(problems.iter().map(|p| format!("problem: {p}")));
    plan.lines.push(match plan.ready {
        true => format!("nothing was changed; `etd move` would move {session} to {to}"),
        false => format!("nothing was changed; a move would stop before {session} does ({} problems)", problems.len()),
    });
    Ok(plan)
}

/// What `source` would send, for the dry run.
fn sent(env: &Env, source: &Source, from: &str, to: &str) -> Vec<String> {
    let work = &source.work;
    let at = work.tip.get(..9).unwrap_or(&work.tip);
    let branch = if work.branch.is_empty() { format!("no branch, at {at}") } else { format!("{} at {at}", work.branch) };
    let mut lines = vec![format!("{} on {from}: Claude Code in {} ({branch})", work.session, source.live.cwd)];
    if state_of(env, source.live.pid).is_some_and(|state| state != "idle") {
        lines.push(format!("{} works now: a move waits for the end of its turn", work.session));
    }
    let commits = if work.bundle { "the commits that origin does not have, " } else { "" };
    lines.push(format!("it would send about {} MB: {commits}the changes and new files, the conversation", work.size.div_ceil(1_000_000)));
    if !work.flags.is_empty() {
        lines.push(format!("claude there gets {}", work.flags.join(" ")));
    }
    if source.flags != work.flags {
        lines.push(format!("{to} would ask for permissions again: skipping them was allowed for {from}"));
    }
    if work.root.join(".gitmodules").exists() {
        lines.push("its submodules would not be checked out there: `git submodule update --init` in the new worktree".into());
    }
    lines
}

/// What `to` found, for the dry run.
fn there(to: &str, found: &Inspection) -> Vec<String> {
    let mut lines: Vec<String> = found.repo.iter().map(|repo| format!("{to} has the repository in {}", repo.display())).collect();
    lines.extend(found.notes.iter().map(|note| format!("{to}: {note}")));
    match found.fork {
        Some(true) => lines.push(format!("{to} has another Claude account: there it would be a copy of the conversation, with a new id")),
        Some(false) => lines.push(format!("{to} has the same Claude account: the conversation goes on as it is")),
        None => {}
    }
    if found.free > 0 {
        lines.push(format!("{to} has {} MB free on its disk, {} MB needed", found.free / 1_000_000, found.need / 1_000_000));
    }
    lines
}

fn agent(session: &str) -> Caller {
    Caller::Agent { session: session.to_string(), claude_session: String::new(), project: String::new(), cwd: String::new() }
}

/// `etd move-out <session> <machine> <id> [<repo>]`: the worker (see the
/// module comment).
async fn out(paths: &Paths, session: &str, to: &str, id: &str, repo: Option<&Path>) -> anyhow::Result<()> {
    let progress = Progress { session: session.into(), to: to.into(), state: "running".into(), lines: Vec::new(), pid: std::process::id() };
    let mut worker = Worker { paths, env: env(), progress, taken: None, asked: false, repo: repo.map(Path::to_path_buf) };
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
async fn start(paths: &Paths, session: &str, to: &str, repo: Option<&str>) -> anyhow::Result<Progress> {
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
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.args(["move-out", session, to, &id]).args(repo).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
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

/// The repository of `work` here: the folder that the move names (`--repo`),
/// else a checkout of the same origin: `~/<project>` first, then one deeper in
/// the home folder (`~/work/app`), the one named `<project>` among several.
/// When nothing has that origin, or the source has none: `~/<project>`, if it
/// has no other origin.
async fn repo_of(env: &Env, work: &Work) -> anyhow::Result<PathBuf> {
    let home = crate::ops::home(env)?;
    let checkout = |dir: &Path| dir.join(".git").exists();
    if let Some(asked) = &work.repo {
        let repo = home.join(asked.strip_prefix("~").unwrap_or(asked));
        ensure!(checkout(&repo), "no repository {} there", repo.display());
        if let (Some(want), Some(has)) = (&work.origin, origin_of(env, &repo).await) {
            ensure!(*want == has, "{} there is a checkout of {has}, not of {want}", repo.display());
        }
        return Ok(repo);
    }
    let mut parts = Path::new(&work.project).components();
    ensure!(matches!((parts.next(), parts.next()), (Some(Component::Normal(_)), None)), "{:?}: not a repository name", work.project);
    let named = home.join(&work.project);
    let Some(want) = &work.origin else {
        ensure!(checkout(&named), "no repository ~/{} there", work.project);
        return Ok(named);
    };
    // None: no `~/<project>`; Some(None): one without origin.
    let has = match checkout(&named) {
        true => Some(origin_of(env, &named).await),
        false => None,
    };
    if has.as_ref().is_some_and(|o| o.as_ref() == Some(want)) {
        return Ok(named);
    }
    let mut same = Vec::new();
    for dir in repos::checkouts(&home, NESTED).into_iter().filter(|d| *d != named) {
        if origin_of(env, &dir).await.as_ref() == Some(want) {
            same.push(dir);
        }
    }
    let alike: Vec<&PathBuf> = same.iter().filter(|d| d.file_name() == Some(OsStr::new(&work.project))).collect();
    if let [one] = alike[..] {
        return Ok(one.clone());
    }
    match (&same[..], has) {
        ([one], _) => Ok(one.clone()),
        ([], Some(None)) => Ok(named),
        ([], Some(Some(other))) => {
            bail!("no checkout of {want} there: ~/{} is one of {other}; clone it, or name one with --repo", work.project)
        }
        ([], None) => bail!("no checkout of {want} there, as ~/{} or deeper; clone it, or name one with --repo", work.project),
        (many, _) => {
            let names: Vec<String> = many.iter().map(|d| d.display().to_string()).collect();
            bail!("{} checkouts of {want} there ({}); name one with --repo", many.len(), names.join(", "))
        }
    }
}

/// The first of `commits` that `repo` does not have.
async fn missing<'a>(env: &Env, repo: &Path, commits: &'a [String]) -> Option<&'a String> {
    for commit in commits {
        if git(env, repo, ["cat-file", "-e", &format!("{commit}^{{commit}}")]).await.is_err() {
            return Some(commit);
        }
    }
    None
}

/// Step 1: may the session come here? Fetches from origin if commits are
/// missing; changes nothing else. `arrived`: the folder of the move is here.
async fn check(env: &Env, work: &Work, arrived: bool) -> anyhow::Result<Checked> {
    let found = inspect(env, work, arrived).await?;
    none(found.problems)?;
    Ok(Checked { fork: found.fork.unwrap_or(true), repo: found.repo })
}

/// [`check`], which goes on after a problem: what it found, and each problem.
async fn inspect(env: &Env, work: &Work, arrived: bool) -> anyhow::Result<Inspection> {
    ensure!(session_ok(&work.session), "{}: not a session name", work.session);
    ensure!(et_proto::logbook::valid_session_id(&work.claude_session), "{}: not a Claude session", work.claude_session);
    let mut found = Inspection::default();
    let mut problem = |e: anyhow::Error| found.problems.push(format!("{e:#}"));
    let repo = repo_of(env, work).await.map_err(&mut problem).ok();
    if let Some(repo) = &repo {
        if missing(env, repo, &work.base).await.is_some() {
            let fetched = git(env, repo, ["fetch", "--quiet", "origin"]).await;
            if let Some(commit) = missing(env, repo, &work.base).await {
                let why = fetched.err().map(|e| format!(" ({e:#})")).unwrap_or_default();
                let commit = commit.get(..9).unwrap_or(commit);
                problem(anyhow::anyhow!("{} there does not have commit {commit}, also not from origin{why}", repo.display()));
            }
        }
    }
    let fork = match login(env).await {
        // Not known: as another account, which always works.
        Ok(Some(org)) => Some(org.is_none() || org != work.org),
        Ok(None) => {
            problem(anyhow::anyhow!("Claude Code there is not logged in (`claude auth login`)"));
            None
        }
        Err(e) => {
            problem(e);
            None
        }
    };
    // Without the repository: the home folder, where it would be.
    let disk = match &repo {
        Some(repo) => et_proto::files::disk(repo),
        None => crate::ops::home(env).and_then(|home| et_proto::files::disk(&home)),
    };
    // Three times: etd's store, the folder that arrives, the worktree. After
    // it arrived, the first two are on the disk.
    let times = if arrived { 1 } else { 3 };
    let need = work.size.saturating_mul(times).saturating_add(FREE_MARGIN);
    let free = disk.map_err(&mut problem).ok().map(|(_, free)| free);
    if let Some(free) = free.filter(|free| *free < need) {
        problem(anyhow::anyhow!("not enough disk there: {} MB free, {} MB needed", free / 1_000_000, need / 1_000_000));
    }
    if let Err(e) = sessions_free(env, work).await {
        problem(e);
    }
    Ok(Inspection { repo, fork, free: free.unwrap_or(0), need, ..found })
}

/// Neither the session nor its conversation runs here.
async fn sessions_free(env: &Env, work: &Work) -> anyhow::Result<()> {
    ensure!(mm::available(env), "manymux (mm) is not installed there");
    mm::wait_for_service(env).await?;
    let sessions = if mm::node_running(env).await { mm::sessions(env).await? } else { Vec::new() };
    ensure!(!sessions.iter().any(|(name, _)| *name == work.session), "a session {} runs there already", work.session);
    let running = Claude::from_env(env).context("no home directory")?.live();
    ensure!(!running.iter().any(|l| l.session_id == work.claude_session), "this conversation runs there already");
    Ok(())
}

/// `move-in plan` (`etd move --dry-run`): what [`inspect`] finds, and the
/// worktree that `take` would make. Changes nothing but a fetch from origin.
async fn plan(env: &Env, work: &Work) -> anyhow::Result<Inspection> {
    let mut found = inspect(env, work, false).await?;
    let Some(repo) = found.repo.clone() else { return Ok(found) };
    let dir = worktree_dir(&repo, &work.session)?;
    let how = match plan_branch(env, &repo, work).await {
        Ok((None, None)) => " with no branch, as on the source".to_string(),
        Ok((Some((branch, None)), _)) => format!(" on a new branch {branch}"),
        Ok((Some((branch, Some(_))), _)) => format!(" on {branch}, moved forward to the session's commit"),
        Ok((None, Some(note))) => format!("; {note}"),
        // Its commits come with the move.
        Err(_) if missing(env, &repo, std::slice::from_ref(&work.tip)).await.is_some() => {
            format!(" on {0}, if {0} has no commits of its own there; else with no branch", work.branch)
        }
        Err(e) => {
            found.problems.push(format!("{e:#}"));
            return Ok(found);
        }
    };
    found.notes.push(format!("a new worktree {}{how}", dir.display()));
    Ok(found)
}

/// A free folder for the worktree of `session`, beside `repo`: `<repo>-<session>`.
fn worktree_dir(repo: &Path, session: &str) -> anyhow::Result<PathBuf> {
    let name = format!("{}-{session}", repo.file_name().context("a repository with no folder name")?.to_string_lossy());
    std::iter::once(name.clone())
        .chain((2..100).map(|n| format!("{name}-{n}")))
        .map(|n| repo.with_file_name(n))
        .find(|d| std::fs::symlink_metadata(d).is_err())
        .context("no free folder name")
}

/// Step 3a: the worktree and the transcript, from the folder that arrived.
/// What it made is on disk before it makes the next thing, for `undo`.
async fn take(paths: &Paths, env: &Env, id: &str, folder: &Path) -> anyhow::Result<Taken> {
    // To the end: an `undo` that comes meanwhile takes back all of it.
    let _lock = lock(paths, id)?;
    let (folder, in_downloads) = arrived(paths, env, folder)?;
    let work: Work = config::read_json(&folder.join("work.json"))?.context("no work.json arrived")?;
    ensure!(work.id == id, "another move arrived");
    let Checked { fork, repo } = check(env, &work, true).await?;
    let repo = repo.context("no repository")?;
    let file = taken_file(paths, id)?;

    if work.bundle {
        let (bundle, to) = (folder.join("commits.bundle"), format!("+HEAD:refs/etd-move/{id}"));
        let words = ["fetch", "--quiet", "--no-tags"].map(OsStr::new).into_iter().chain([bundle.as_os_str(), OsStr::new(&to)]);
        git(env, &repo, words).await?;
    }
    let dir = worktree_dir(&repo, &work.session)?;
    let mut taken = Taken { work, repo, dir, fork, ..Default::default() };
    let (branch, note) = plan_branch(env, &taken.repo, &taken.work).await?;
    taken.notes.extend(note);
    taken.branch = branch;
    config::write_json(&file, &taken)?;
    add_worktree(env, &taken).await?;

    let (work, dir) = (taken.work.clone(), taken.dir.clone());
    for (patch, more) in [("staged.patch", &["--index"][..]), ("unstaged.patch", &[])] {
        let patch = folder.join(patch);
        if std::fs::metadata(&patch)?.len() > 0 {
            let words = ["apply", "--binary", "--whitespace=nowarn"].iter().chain(more).map(OsStr::new).chain([patch.as_os_str()]);
            git(env, &dir, words).await?;
        }
    }
    let new = folder.join("new.tar");
    if new.exists() {
        run_tar(tar(env, &dir).arg("-xf").arg(&new), COMMAND).await?;
    }
    if dir.join(".gitmodules").exists() {
        taken.notes.push(format!("its submodules are not checked out there: git -C {} submodule update --init", dir.display()));
    }
    let cwd = dir.join(&work.inside);
    std::fs::create_dir_all(&cwd)?;

    // The conversation, for claude started in `cwd`.
    let projects = claude_dir(env)?.join("projects");
    let name = format!("{}.jsonl", work.claude_session);
    taken.transcript = projects.join(project_folder(&cwd.canonicalize()?)).join(&name);
    taken.others = conversations(&taken.transcript);
    // An older copy (it was here before) must not be found instead.
    for old in std::fs::read_dir(&projects).into_iter().flatten().flatten().map(|d| d.path().join(&name)).filter(|p| p.is_file()) {
        let now = old.with_extension(format!("jsonl.before-{id}"));
        taken.renamed.push((now.clone(), old.clone()));
        config::write_json(&file, &taken)?;
        std::fs::rename(&old, &now)?;
    }
    config::write_json(&file, &taken)?;
    put_conversation(env, &folder, &work, &dir, &taken.transcript).await?;
    if let Some(config) = board::claude_config(env) {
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
async fn put_conversation(env: &Env, folder: &Path, work: &Work, dir: &Path, transcript: &Path) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(folder.join("transcript.jsonl"))?;
    let roots: Vec<&Path> = std::iter::once(&work.root).chain(&work.aliases).map(PathBuf::as_path).collect();
    let text = relocate(&text, &roots, dir)?;
    private::write(transcript, text.as_bytes())?;
    let results = folder.join("beside.tar");
    if results.exists() {
        untar_private(env, transcript.parent().context("no folder")?, &results).await?;
    }
    Ok(())
}

type Branch = Option<(String, Option<String>)>;

/// How the worktree gets the branch: a new one, or the one there moved
/// forward. `None` with a note: a detached HEAD, because the branch there is
/// checked out or has other commits.
async fn plan_branch(env: &Env, repo: &Path, work: &Work) -> anyhow::Result<(Branch, Option<String>)> {
    let branch = &work.branch;
    if branch.is_empty() {
        return Ok((None, None));
    }
    let full = format!("refs/heads/{branch}");
    let Ok(old) = git_text(env, repo, ["rev-parse", "--verify", "--quiet", &full]).await else {
        return Ok((Some((branch.clone(), None)), None));
    };
    let detached = |why: &str| Ok((None, Some(format!("{branch} {why} there, so the worktree has its commits with no branch"))));
    let used = format!("branch {full}");
    if git_text(env, repo, ["worktree", "list", "--porcelain"]).await?.lines().any(|l| l == used) {
        return detached("is checked out in another folder");
    }
    if let Some(tip) = missing(env, repo, std::slice::from_ref(&work.tip)).await {
        bail!("{} has no commit {tip} yet", repo.display());
    }
    if git(env, repo, ["merge-base", "--is-ancestor", &old, &work.tip]).await.is_err() {
        return detached("has other commits");
    }
    Ok((Some((branch.clone(), Some(old))), None))
}

async fn add_worktree(env: &Env, taken: &Taken) -> anyhow::Result<()> {
    let (repo, tip) = (&taken.repo, OsStr::new(&taken.work.tip));
    let (add, dir) = (["worktree", "add", "--quiet"].map(OsStr::new), taken.dir.as_os_str());
    let Some((branch, old)) = &taken.branch else {
        return git(env, repo, add.into_iter().chain([OsStr::new("--detach"), dir, tip])).await.map(drop);
    };
    let how = if old.is_some() { "-B" } else { "-b" };
    git(env, repo, add.into_iter().chain(["--no-track", how, branch].map(OsStr::new)).chain([dir, tip])).await?;
    let theirs = format!("refs/remotes/origin/{branch}");
    if old.is_none() && git(env, repo, ["rev-parse", "--verify", "--quiet", &theirs]).await.is_ok() {
        git(env, repo, ["branch", "--quiet", &format!("--set-upstream-to=origin/{branch}"), branch]).await?;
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
async fn copy_here(env: &Env, work: &Work, cwd: &Path, words: &str) -> anyhow::Result<String> {
    let mut claude = command(env, "claude");
    claude.args(["-p", "--resume", &work.claude_session, "--fork-session", "--output-format", "json"]).args(&work.flags).arg(words);
    // Its hooks tell the Board about the session it will run in.
    claude.env("MM_SESSION", &work.session).current_dir(cwd);
    let out = run(&mut claude, "claude, to make a copy,", COPY).await?;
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
    let copy = match taken.fork {
        // Stopped half way, it does not say what it made, and `undo` may
        // have been here already.
        true => Some(copy_here(env, &taken.work, &cwd, &words).await.inspect_err(|_| remove_copies(&taken))?),
        false => None,
    };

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
    start_session(env, &now.work.session, &command).await
}

/// Removes the conversation `copy`, made from `transcript`.
fn remove_copy(transcript: &Path, copy: &str) {
    let _ = std::fs::remove_file(transcript.with_file_name(format!("{copy}.jsonl")));
}

/// The names of the conversations in the folder of `transcript`.
fn conversations(transcript: &Path) -> BTreeSet<String> {
    let files = transcript.parent().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten();
    files.map(|f| f.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".jsonl")).collect()
}

/// In a transcript: this move's first prompt.
fn marker(id: &str) -> String {
    format!("(etd move {id})")
}

/// Removes the copies of the move's conversation that were made here, also
/// one whose id claude did not get to say: new here, with this move's prompt.
fn remove_copies(taken: &Taken) {
    let marker = marker(&taken.work.id);
    for name in conversations(&taken.transcript).difference(&taken.others) {
        let file = taken.transcript.with_file_name(name);
        let ours = || std::fs::read(&file).is_ok_and(|text| String::from_utf8_lossy(&text).contains(&marker));
        if file != taken.transcript && ours() {
            let _ = std::fs::remove_file(&file);
            let _ = std::fs::remove_dir_all(file.with_extension(""));
        }
    }
}

/// Step 3c: claude answered in the new session. Waits up to 20 s for it.
async fn running(paths: &Paths, env: &Env, id: &str) -> anyhow::Result<bool> {
    let (lock, taken) = going_on(paths, id)?;
    drop(lock);
    if taken.runs {
        return Ok(true);
    }
    let (mut answers, mut dialog) = (Answers::new(marker(id)), 0);
    let expected = taken.copy.as_ref().unwrap_or(&taken.work.claude_session);
    for _ in 0..20 {
        let live = claude_in(env, &taken.work.session).await.context("claude ended at once there")?;
        if let Some(live) = live {
            let state = state_of(env, live.pid).unwrap_or_default();
            dialog = if state == "waiting" { dialog + 1 } else { 0 };
            ensure!(dialog < DIALOG, "claude there asks something before it goes on");
            // A copy has its answer already: it runs when it is at its prompt.
            let ready = live.session_id == *expected && (taken.copy.is_none() || state == "idle");
            let said = answers.look(&live.transcript)?;
            if ready && matches!(said, Some(Ok(()))) {
                // `end` may have been here since: then it does not run.
                let (_lock, mut taken) = going_on(paths, id)?;
                // It runs: the move is over here.
                if taken.work.bundle {
                    let _ = git(env, &taken.repo, ["update-ref", "-d", &format!("refs/etd-move/{id}")]).await;
                }
                // Kept until the source knows (`done`).
                taken.runs = true;
                config::write_json(&taken_file(paths, id)?, &taken)?;
                return Ok(true);
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if let Some(Err(e)) = answers.said {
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
async fn end(paths: &Paths, env: &Env, id: &str) -> anyhow::Result<bool> {
    let Some((_lock, mut taken)) = locked(paths, id)? else { return Ok(false) };
    if !taken.runs {
        cancel(paths, env, &mut taken).await?;
    }
    Ok(taken.runs)
}

/// Nothing starts here any more, and what started ends. By who holds the lock.
async fn cancel(paths: &Paths, env: &Env, taken: &mut Taken) -> anyhow::Result<()> {
    let file = taken_file(paths, &taken.work.id)?;
    taken.cancelled = true;
    config::write_json(&file, taken)?;
    if taken.started {
        end_session(env, &taken.work.session).await?;
        taken.started = false;
        config::write_json(&file, taken)?;
    }
    Ok(())
}

/// What arrived for the move `id` in `folder`: `move-<id>`, or `move-<id> (2)`
/// when it was sent again (`files::claim`).
fn arrivals(folder: &Path, id: &str) -> Vec<PathBuf> {
    let name = format!("move-{id}");
    let ours = |n: &str| n.strip_prefix(&name).is_some_and(|rest| rest.is_empty() || rest.starts_with(" ("));
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    entries.filter(|e| e.file_name().to_str().is_some_and(ours)).map(|e| e.path()).filter(|p| p.is_dir()).collect()
}

/// Step 4: removes what this move made here, and nothing else. All of it is
/// still on the source.
async fn undo(paths: &Paths, env: &Env, id: &str) -> anyhow::Result<()> {
    // Waits for a `take` that still runs.
    let _lock = lock(paths, id)?;
    // What cannot be removed keeps nothing else from being put back. Then the
    // state stays, for another `undo`.
    let mut failed: Vec<anyhow::Error> = Vec::new();
    // What arrived, if `take` did not get to its end.
    for folder in arrivals(&dir(paths), id) {
        failed.extend(std::fs::remove_dir_all(&folder).with_context(|| format!("remove {}", folder.display())).err());
    }
    // From an older etd (`arrived`).
    if let Ok(downloads) = files::downloads(env) {
        for folder in arrivals(&downloads, id) {
            failed.extend(files::unshare(paths, &downloads, &folder.display().to_string()).err());
        }
    }
    if let Some(mut taken) = config::read_json::<Taken>(&taken_file(paths, id)?)? {
        if taken.runs {
            return Ok(()); // an older source's: the session is in use
        }
        cancel(paths, env, &mut taken).await?;
        failed.extend(remove_worktree(env, &taken).await.err());
        failed.extend(put_conversations_back(&taken).err());
    }
    if !failed.is_empty() {
        bail!("{}", failed.iter().map(|e| format!("{e:#}")).collect::<Vec<_>>().join("; "));
    }
    forget(paths, id)
}

/// Removes the worktree and the commits of `taken`, and puts its branch back.
async fn remove_worktree(env: &Env, taken: &Taken) -> anyhow::Result<()> {
    let repo = &taken.repo;
    let words = ["worktree", "remove", "--force"].map(OsStr::new).into_iter().chain([taken.dir.as_os_str()]);
    let removed = git(env, repo, words).await;
    // Also for a folder that is gone: git may still count it as a worktree.
    if taken.dir.join(".git").exists() {
        removed?;
    }
    if let Some((branch, old)) = &taken.branch {
        let full = format!("refs/heads/{branch}");
        // Only while it is where this move put it.
        if git_text(env, repo, ["rev-parse", "--verify", "--quiet", &full]).await.is_ok_and(|at| at == taken.work.tip) {
            match old {
                Some(old) => git(env, repo, ["update-ref", &full, old, &taken.work.tip]).await?,
                None => git(env, repo, ["branch", "--quiet", "-D", branch]).await?,
            };
        }
    }
    if taken.work.bundle {
        let _ = git(env, repo, ["update-ref", "-d", &format!("refs/etd-move/{}", taken.work.id)]).await;
    }
    Ok(())
}

/// Removes the conversation that came with `taken`, and gives older copies
/// their names again.
fn put_conversations_back(taken: &Taken) -> anyhow::Result<()> {
    if !taken.transcript.as_os_str().is_empty() {
        let _ = std::fs::remove_file(&taken.transcript);
        let _ = std::fs::remove_dir_all(taken.transcript.with_extension(""));
        if let Some(copy) = &taken.copy {
            remove_copy(&taken.transcript, copy);
        }
        remove_copies(taken);
    }
    let mut result = Ok(());
    for (now, before) in &taken.renamed {
        if now.is_file() && !before.exists() {
            result = result.and(std::fs::rename(now, before).with_context(|| format!("put {} back", before.display())));
        }
    }
    result
}

// ---- the commands ----

/// `etd move-in <step> …`, run by the source (see the module comment).
/// Prints JSON.
pub async fn cli_in(paths: &Paths, args: &[&str]) -> anyhow::Result<()> {
    tokio::spawn(async {
        if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            term.recv().await;
            stopping().send_replace(true);
        }
    });
    let env = env();
    let line = tokio::select! {
        line = step(paths, &env, args) => line?,
        // Its command had the time to end.
        () = async { stopped().await; tokio::time::sleep(GRACE * 3 / 2).await } => bail!("stopped"),
    };
    println!("{line}");
    Ok(())
}

async fn step(paths: &Paths, env: &Env, args: &[&str]) -> anyhow::Result<String> {
    let runs = |runs| serde_json::to_string(&Running { runs });
    Ok(match args {
        ["check", work] => serde_json::to_string(&check(env, &serde_json::from_str(work)?, false).await?)?,
        ["plan", work] => serde_json::to_string(&plan(env, &serde_json::from_str(work)?).await?)?,
        ["take", id, folder] => serde_json::to_string(&take(paths, env, id, Path::new(folder)).await?)?,
        ["start", id] => {
            start_here(paths, env, id).await?;
            runs(false)?
        }
        ["running", id] => runs(running(paths, env, id).await?)?,
        ["end", id] => runs(end(paths, env, id).await?)?,
        ["done", id] => {
            done(paths, id)?;
            runs(true)?
        }
        ["undo", id] => {
            undo(paths, env, id).await?;
            runs(false)?
        }
        ["claim", session, task] => {
            board::ask_as(paths, agent(session), Op::Change { id: task.parse()?, change: Change::Claim }).await?;
            runs(true)?
        }
        _ => bail!("{USAGE}"),
    })
}

/// `etd move-out …`: the worker that `start` runs.
pub async fn cli_out(paths: &Paths, args: &[&str]) -> anyhow::Result<()> {
    let (session, to, id, repo) = match args {
        [session, to, id] => (session, to, id, None),
        [session, to, id, repo] => (session, to, id, Some(Path::new(repo))),
        _ => bail!("{USAGE}"),
    };
    out(paths, session, to, id, repo).await
}

/// `etd move …`.
pub async fn cli(paths: &Paths, args: &[&str]) -> anyhow::Result<()> {
    if matches!(args, [] | ["help" | "--help" | "-h"]) {
        println!("{USAGE}");
        return Ok(());
    }
    let me = config::load_or_create_key(&paths.key())?.public();
    let own = board::own_name(paths, me)?;
    let split = |who: &str| match who.split_once('/') {
        Some((machine, session)) => (machine.to_string(), session.to_string()),
        None => (own.clone(), who.to_string()),
    };
    if let ["--status", who] = args {
        let (machine, session) = split(who);
        // It is the name of a file.
        ensure!(session_ok(&session), "{session}: not a session name");
        println!("{}", serde_json::to_string(&status(paths, &own, &machine, &session).await?)?);
        return Ok(());
    }
    let (mut json, mut dry, mut repo, mut words) = (false, false, None, Vec::new());
    let mut rest = args.iter().copied();
    while let Some(word) = rest.next() {
        match word {
            "--start" => json = true,
            "--dry-run" => dry = true,
            "--repo" => repo = Some(rest.next().filter(|r| !r.is_empty()).context(USAGE)?),
            _ if word.starts_with('-') => bail!("{USAGE}"),
            _ => words.push(word),
        }
    }
    let [who, to] = words[..] else { bail!("{USAGE}") };
    let (machine, session) = split(who);
    if dry {
        let plan = match machine == own {
            true => dry_run(paths, &session, to, repo).await?,
            false => etd_on(paths, &machine, &start_words(&session, to, repo, true)).await?,
        };
        if json {
            println!("{}", serde_json::to_string(&plan)?);
            return Ok(());
        }
        let last = plan.lines.len().saturating_sub(usize::from(!plan.ready));
        plan.lines[..last].iter().for_each(|line| println!("{line}"));
        ensure!(plan.ready, "{}", plan.lines.last().map_or("the move would not go", String::as_str));
        return Ok(());
    }
    let progress = begin(paths, &own, &machine, &session, to, repo).await?;
    if json {
        println!("{}", serde_json::to_string(&progress)?);
        return Ok(());
    }
    let itself = machine == own && std::env::var("MM_SESSION").is_ok_and(|s| s == session);
    if itself && std::env::var_os("CLAUDECODE").is_some() {
        println!("{session} moves to {to} when this turn ends. End it now: waiting here would hold the move up.");
        return Ok(());
    }
    follow(paths, &own, &machine, &session).await
}

/// `etd move --start …` for the source machine.
fn start_words<'a>(session: &'a str, to: &'a str, repo: Option<&'a str>, dry: bool) -> Vec<&'a str> {
    let mut words = vec!["move", "--start"];
    if dry {
        words.push("--dry-run");
    }
    if let Some(repo) = repo {
        words.extend(["--repo", repo]);
    }
    words.extend([session, to]);
    words
}

async fn begin(paths: &Paths, own: &str, machine: &str, session: &str, to: &str, repo: Option<&str>) -> anyhow::Result<Progress> {
    if machine == own {
        return start(paths, session, to, repo).await;
    }
    etd_on(paths, machine, &start_words(session, to, repo, false)).await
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
    fn what_is_left_of_old_moves_goes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into());
        let moves = super::dir(&paths);
        let id = "00112233aabbccdd";
        for folder in [format!("out-{id}/move-{id}"), format!("move-{id}"), format!("move-{id} (2)"), "move-house".into(), "out-x".into()] {
            std::fs::create_dir_all(moves.join(&folder)).unwrap();
            std::fs::write(moves.join(folder).join("transcript.jsonl"), "{}").unwrap();
        }
        config::write_json(&moves.join(format!("in-{id}.json")), &Taken::default()).unwrap();
        drop(lock(&paths, id).unwrap());
        for (session, state, pid) in [("fix", "done", 0), ("run", "running", std::process::id())] {
            let progress = Progress { session: session.into(), state: state.into(), pid, ..Default::default() };
            config::write_json(&progress_file(&paths, session), &progress).unwrap();
        }
        let left = || -> BTreeSet<String> { retention::entries(&moves).map(|(name, _)| name).collect() };
        let (all, now) = (left(), config::now_secs());
        assert_eq!(clean(&paths, now + DAY / 2).unwrap(), 0);
        assert_eq!(left(), all, "a move may still run");
        // A step of the move runs: its record stays.
        let held = lock(&paths, id).unwrap();
        assert_eq!(clean(&paths, now + 2 * DAY).unwrap(), 3);
        assert!(moves.join(format!("in-{id}.json")).exists());
        drop(held);
        assert_eq!(clean(&paths, now + 2 * DAY).unwrap(), 1);
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<BTreeSet<_>>();
        assert_eq!(left(), names(&["fix.json", "run.json", "move-house", "out-x"]));
        assert_eq!(clean(&paths, now + 31 * DAY).unwrap(), 1);
        assert_eq!(left(), names(&["run.json", "move-house", "out-x"]), "not one that runs, and nothing that is no move's");
    }

    #[test]
    fn flags_stop_at_the_prompt() {
        let words = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert_eq!(flags_of("claude --model opus -r abc --effort=high fix --model haiku"), words("--model opus --effort high"));
        assert_eq!(flags_of("claude You work on --dangerously-skip-permissions"), words(""));
        let all = flags_of("claude --dangerously-skip-permissions --model claude-opus-5-6[1m] --permission-mode bypassPermissions");
        assert_eq!(all, words("--dangerously-skip-permissions --model claude-opus-5-6[1m] --permission-mode bypassPermissions"));
        assert_eq!(flags_elsewhere(&all), words("--model claude-opus-5-6[1m]"));
        assert_eq!(flags_elsewhere(&words("--permission-mode plan")), words("--permission-mode plan"));
        // Board #270: an option that stays here does not hide the ones after it.
        for before in
            ["--verbose", "-c", "--ide --chrome", "--agent reviewer", "--settings=x.json", "--add-dir /a --verbose", "-r", "--new-one"]
        {
            assert_eq!(flags_of(&format!("claude {before} --model opus fix it")), words("--model opus"), "{before}");
        }
        // It can have a value of many words, or be followed by the prompt.
        for before in ["--append-system-prompt You are", "--ide fix", "--name my fix", "--new-one fix"] {
            assert_eq!(flags_of(&format!("claude {before} --dangerously-skip-permissions")), words(""), "{before}");
        }
    }

    /// Board #243.
    #[tokio::test]
    async fn a_move_is_private_and_no_file_name_is_an_option() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (root, there) = (tmp.path().join("proj"), tmp.path().join("there"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&there).unwrap();
        let env = env();
        git(&env, &root, ["init", "-q"]).await.unwrap();
        let commit = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", "first"];
        git(&env, &root, commit).await.unwrap();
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
        pack(&env, &work, &transcript, &out.join("move-1")).await.unwrap();
        let folder = out.join("move-1");
        run_tar(tar(&env, &there).arg("-xf").arg(folder.join("new.tar")), COMMAND).await.unwrap();
        for name in names {
            assert_eq!(std::fs::read_to_string(there.join(name)).unwrap(), name);
        }
        assert!(!root.join("ran").exists() && !there.join("ran").exists());

        let taken = tmp.path().join("projects/y").join(format!("{id}.jsonl"));
        std::fs::create_dir_all(taken.parent().unwrap()).unwrap();
        put_conversation(&env, &folder, &work, &there, &taken).await.unwrap();
        let beside = taken.with_extension("");
        for path in [&out, &folder, &taken, &beside, &beside.join("subagents"), &beside.join("subagents/a.jsonl")] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{}: {mode:o}", path.display());
        }
    }

    /// This environment, with a home of its own.
    fn env_in(home: &Path) -> Env {
        let mut env = env();
        env.insert("HOME".into(), home.display().to_string());
        env.insert("GIT_CONFIG_GLOBAL".into(), "/dev/null".into());
        for (name, value) in [("NAME", "t"), ("EMAIL", "t@example.invalid")] {
            env.insert(format!("GIT_AUTHOR_{name}"), value.into());
            env.insert(format!("GIT_COMMITTER_{name}"), value.into());
        }
        env.remove("CLAUDE_CONFIG_DIR");
        env
    }

    async fn commit(env: &Env, root: &Path, name: &str) -> String {
        git(env, root, ["commit", "-q", "--allow-empty", "-m", name]).await.unwrap();
        git_text(env, root, ["rev-parse", "HEAD"]).await.unwrap()
    }

    /// A repository `name` in `home` with one commit, and claude in it.
    async fn repository(env: &Env, home: &Path, name: &str) -> (PathBuf, Live) {
        let root = home.canonicalize().unwrap().join(name);
        std::fs::create_dir_all(&root).unwrap();
        git(env, &root, ["init", "-q", "-b", "main"]).await.unwrap();
        commit(env, &root, "first").await;
        let transcript = home.join(format!("projects-{name}/s.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "{\"type\":\"session-owner\",\"organizationUuid\":\"o\"}\n").unwrap();
        let cwd = root.display().to_string();
        (root, Live { agent: "claude", pid: 0, session_id: "s".into(), cwd, status: String::new(), transcript, leaf: None })
    }

    /// Board #262: origin gets the commits, or some of them, after `gather`.
    #[tokio::test]
    async fn the_bundle_builds_on_what_the_target_was_asked_for() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        let (root, live) = repository(&env, tmp.path(), "proj").await;
        let there = tmp.path().join("there");
        let gathered = || async { gather(&env, "alpha", "fix", "1", &live).await.unwrap() };
        let origin_has = async |commit: &str| {
            git(&env, &root, ["update-ref", "refs/remotes/origin/main", commit]).await.unwrap();
        };

        let first = git_text(&env, &root, ["rev-parse", "HEAD"]).await.unwrap();
        // No origin and one commit: the target must have it, and nothing is sent.
        let alone = gathered().await;
        assert_eq!((alone.bundle, &alone.base), (false, &vec![first.clone()]));
        origin_has(&first).await;
        git(&env, tmp.path(), [OsStr::new("clone"), OsStr::new("-q"), root.as_os_str(), there.as_os_str()]).await.unwrap();
        let (second, tip) = (commit(&env, &root, "second").await, commit(&env, &root, "third").await);
        for (n, fetched) in [&second, &tip].into_iter().enumerate() {
            origin_has(&first).await;
            let work = gathered().await;
            assert_eq!((work.bundle, &work.base), (true, &vec![first.clone()]));
            origin_has(fetched).await;
            let out = tmp.path().join(format!("out-{n}"));
            pack(&env, &work, &live.transcript, &out).await.unwrap();
            // The target has `base`, and no more.
            let to = tmp.path().join(format!("there-{n}"));
            git(&env, tmp.path(), [OsStr::new("clone"), OsStr::new("-q"), there.as_os_str(), to.as_os_str()]).await.unwrap();
            let bundle = out.join("commits.bundle");
            git(&env, &to, [OsStr::new("fetch"), OsStr::new("-q"), bundle.as_os_str(), OsStr::new("+HEAD:refs/etd-move/1")]).await.unwrap();
            assert_eq!(git_text(&env, &to, ["rev-parse", "refs/etd-move/1"]).await.unwrap(), tip);
        }
    }

    /// Board #270: what a git hook sets names another repository, and hooks,
    /// prompts and another language are not for etd. The user's ssh is.
    #[tokio::test]
    async fn git_works_in_its_folder_and_as_the_user_reaches_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = env_in(tmp.path());
        let ((root, _), (other, _)) = (repository(&plain, tmp.path(), "proj").await, repository(&plain, tmp.path(), "other").await);
        let mut env = plain.clone();
        for (name, value) in [("GIT_DIR", other.join(".git")), ("GIT_WORK_TREE", other.clone()), ("GIT_INDEX_FILE", other.join("index"))] {
            env.insert(name.into(), value.display().to_string());
        }
        let top = git_path(&env, &root, &["rev-parse", "--show-toplevel"]).await.unwrap();
        assert_eq!(top, root);

        let ran = tmp.path().join("ran");
        std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
        crate::testing::script(&root.join(".git/hooks"), "post-commit", &format!("touch '{}'", ran.display()));
        commit(&env, &root, "second").await;
        assert!(!ran.exists(), "a hook ran");

        // The user's way to origin, from the environment and from git's config.
        let ssh = tmp.path().join("my-ssh");
        crate::testing::script(tmp.path(), "my-ssh", "echo \"mine: $LC_ALL $GIT_ASKPASS\" >&2; exit 1");
        git(&env, &root, ["remote", "add", "origin", "ssh://git@example.invalid/x"]).await.unwrap();
        let mut mine = env.clone();
        mine.insert("GIT_SSH_COMMAND".into(), ssh.display().to_string());
        let e = git(&mine, &root, ["fetch", "origin"]).await.unwrap_err();
        assert!(format!("{e:#}").contains("mine: C false"), "{e:#}");
        env.remove("GIT_SSH_COMMAND");
        git(&env, &root, ["config", "core.sshCommand", ssh.to_str().unwrap()]).await.unwrap();
        let e = git(&env, &root, ["fetch", "origin"]).await.unwrap_err();
        assert!(format!("{e:#}").contains("mine: C false"), "{e:#}");
    }

    /// Board #270: git that waits for good is stopped, with what it started.
    #[tokio::test]
    async fn git_that_does_not_end_is_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        let (root, _) = repository(&env, tmp.path(), "proj").await;
        let pid = tmp.path().join("pid");
        let alias = format!("alias.wait=!sleep 60 & echo $! > '{}'; wait", pid.display());
        let begun = std::time::Instant::now();
        let e = git_within(&env, &root, ["-c", &alias, "wait"], Duration::from_secs(1)).await.unwrap_err();
        assert!(format!("{e:#}").contains("took more than 1 s"), "{e:#}");
        assert!(begun.elapsed() < Duration::from_secs(20));
        let pid = crate::group::testing::pid_in(&pid).await;
        assert!(crate::group::testing::ends(pid).await, "sleep {pid} still runs");
    }

    /// Board #270: before the session is stopped, a move says what would not
    /// come along.
    #[tokio::test]
    async fn a_dirty_submodule_does_not_move() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        let ((root, live), (lib, _)) = (repository(&env, tmp.path(), "proj").await, repository(&env, tmp.path(), "lib").await);
        let add = [&["-c", "protocol.file.allow=always", "submodule", "--quiet", "add"][..], &[lib.to_str().unwrap(), "the lib"]].concat();
        git(&env, &root, add).await.unwrap();
        commit(&env, &root, "with lib").await;
        let gathered = || gather(&env, "alpha", "fix", "1", &live);
        gathered().await.expect("a clean submodule");

        let sub = root.join("the lib");
        let dirty = |e: anyhow::Error| format!("{e:#}").contains("the submodule the lib in ");
        std::fs::write(sub.join("new"), "").unwrap();
        assert!(gathered().await.is_err_and(dirty), "a new file");
        std::fs::remove_file(sub.join("new")).unwrap();
        commit(&env, &sub, "second").await;
        assert!(gathered().await.is_err_and(dirty), "a commit that the repository does not name");
        // A dry run says it, and goes on.
        let (_, stops) = gather_all(&env, "alpha", "fix", "1", &live).await.unwrap();
        assert!(stops.len() == 1 && stops[0].contains("the submodule the lib in "), "{stops:?}");
        git(&env, &root, ["commit", "-qam", "lib: second"]).await.unwrap();
        gathered().await.expect("clean again");
    }

    /// Board #290: the target takes a checkout of the same origin, also one
    /// deeper in its home folder, and not one that only has the same name.
    #[tokio::test]
    async fn the_target_finds_the_checkout_of_the_same_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, env) = (tmp.path(), env_in(tmp.path()));
        let checkout = async |dir: &str, origin: &str| {
            let dir = home.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            git(&env, &dir, ["init", "-q"]).await.unwrap();
            git(&env, &dir, ["remote", "add", "origin", origin]).await.unwrap();
            dir
        };
        let other = checkout("app", "https://github.com/x/other.git").await;
        let nested = checkout("work/app", "git@github.com:o/app.git").await;
        // A worktree of it, and a folder that is no checkout.
        std::fs::create_dir_all(home.join("work/app-fix")).unwrap();
        std::fs::write(home.join("work/app-fix/.git"), "gitdir: x").unwrap();
        std::fs::create_dir_all(home.join("notes/2026")).unwrap();
        let work = |origin: Option<&str>, repo: Option<&str>| Work {
            project: "app".into(),
            origin: origin.map(String::from),
            repo: repo.map(PathBuf::from),
            ..Default::default()
        };
        let found = async |w: Work| repo_of(&env, &w).await.map_err(|e| format!("{e:#}"));

        assert_eq!(found(work(Some("github.com/o/app"), None)).await, Ok(nested.clone()), "the same origin, deeper");
        assert_eq!(found(work(None, None)).await, Ok(other.clone()), "a source without origin: ~/<project>");
        let none = found(work(Some("github.com/o/none"), None)).await.unwrap_err();
        assert!(none.contains("~/app is one of github.com/x/other") && none.contains("--repo"), "{none}");
        assert_eq!(found(work(Some("github.com/o/app"), Some("~/work/app"))).await, Ok(nested.clone()));
        assert_eq!(found(work(None, Some(nested.to_str().unwrap()))).await, Ok(nested.clone()), "absolute");
        let wrong = found(work(Some("github.com/o/app"), Some("app"))).await.unwrap_err();
        assert!(wrong.contains("is a checkout of github.com/x/other, not of github.com/o/app"), "{wrong}");

        // Of several, the one with the name; of several with it, none.
        checkout("old/app-copy", "https://github.com/o/app").await;
        assert_eq!(found(work(Some("github.com/o/app"), None)).await, Ok(nested.clone()));
        checkout("old/app", "https://github.com/o/app").await;
        let two = found(work(Some("github.com/o/app"), None)).await.unwrap_err();
        assert!(two.contains("3 checkouts of github.com/o/app") && two.contains("--repo"), "{two}");
        // ~/<project> of that origin comes first.
        git(&env, &other, ["remote", "set-url", "origin", "https://github.com/O/app"]).await.unwrap();
        assert_eq!(found(work(Some("github.com/o/app"), None)).await, Ok(other.clone()));
        // Without origin and with nothing else of that origin: as before.
        git(&env, &other, ["remote", "remove", "origin"]).await.unwrap();
        assert_eq!(found(work(Some("github.com/o/none"), None)).await, Ok(other.clone()));
        assert_eq!(worktree_dir(&nested, "fix").unwrap(), home.join("work/app-fix-2"));
    }

    /// Board #290: the check for a dry run says every problem, not the first.
    #[tokio::test]
    async fn a_dry_run_hears_every_problem_of_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = env_in(tmp.path());
        repository(&env, tmp.path(), "proj").await;
        let (root, bin) = (tmp.path().join("proj"), tmp.path().join("bin"));
        std::fs::create_dir_all(&bin).unwrap();
        crate::testing::script(&bin, "claude", r#"echo '{"loggedIn": false}'"#);
        env.insert("PATH".into(), format!("{}:{}", bin.display(), env["PATH"]));
        let tip = git_text(&env, &root, ["rev-parse", "HEAD"]).await.unwrap();
        let work = Work {
            session: "fix".into(),
            claude_session: "14bbbb56-d376-4aeb-868a-1e3b09abb04e".into(),
            project: "proj".into(),
            branch: "new".into(),
            tip: tip.clone(),
            base: vec![tip],
            size: u64::MAX / 4,
            ..Default::default()
        };
        let found = plan(&env, &work).await.unwrap();
        let problems = found.problems.join("\n");
        assert!(problems.contains("not logged in") && problems.contains("not enough disk there"), "{problems}");
        assert_eq!((found.repo.as_deref(), found.fork), (Some(root.as_path()), None));
        let worktree = format!("a new worktree {} on a new branch new", root.with_file_name("proj-fix").display());
        assert_eq!(found.notes, [worktree]);
        let checked = format!("{:#}", check(&env, &work, false).await.unwrap_err());
        assert!(checked.contains("not logged in") && checked.contains("not enough disk there"), "{checked}");
        // A branch there, and commits that come with the move.
        git(&env, &root, ["branch", "old"]).await.unwrap();
        let work = Work { branch: "old".into(), tip: "1".repeat(40), size: 0, ..work };
        let notes = plan(&env, &work).await.unwrap().notes;
        assert!(notes[0].ends_with("on old, if old has no commits of its own there; else with no branch"), "{notes:?}");
    }

    /// Board #270: the commits in a shallow clone may build on ones that
    /// nobody has here.
    #[tokio::test]
    async fn a_shallow_clone_sends_no_commit_without_its_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        let (full, _) = repository(&env, tmp.path(), "full").await;
        commit(&env, &full, "second").await;
        let (root, live) = repository(&env, tmp.path(), "proj").await;
        std::fs::remove_dir_all(&root).unwrap();
        let url = format!("file://{}", full.display());
        git(&env, tmp.path(), ["clone", "-q", "--depth", "1", &url, root.to_str().unwrap()]).await.unwrap();
        commit(&env, &root, "mine").await;
        let gathered = || gather(&env, "alpha", "fix", "1", &live);
        let work = gathered().await.unwrap();
        assert!(work.bundle && work.base.len() == 1, "origin has what it builds on");
        // origin's branch is another line now, of which this has a part.
        let (cut, tree) = (git_text(&env, &root, ["rev-parse", "HEAD^"]).await.unwrap(), "HEAD^{tree}");
        let old = git_text(&env, &root, ["commit-tree", "-m", "old", tree]).await.unwrap();
        let merged = git_text(&env, &root, ["commit-tree", "-m", "merge", "-p", "HEAD", "-p", &old, tree]).await.unwrap();
        git(&env, &root, ["reset", "-q", "--hard", &merged]).await.unwrap();
        git(&env, &root, ["update-ref", "refs/remotes/origin/main", &old]).await.unwrap();
        git(&env, &root, ["symbolic-ref", "-d", "refs/remotes/origin/HEAD"]).await.unwrap();
        let e = gathered().await.map(|w| w.base).unwrap_err();
        assert!(format!("{e:#}").contains("shallow clone") && format!("{e:#}").contains(&cut[..9]), "{e:#}");
    }

    /// Board #270: all that is sent, and the target's disk must hold.
    #[tokio::test]
    async fn the_size_counts_the_bundle_and_the_files_beside_the_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        let (root, live) = repository(&env, tmp.path(), "proj").await;
        let size = async || gather(&env, "alpha", "fix", "1", &live).await.unwrap().size;
        let before = size().await;
        let beside = live.transcript.with_extension("").join("subagents");
        std::fs::create_dir_all(&beside).unwrap();
        std::fs::write(beside.join("a.jsonl"), vec![b'x'; 50_000]).unwrap();
        assert_eq!(size().await, before + 50_000);

        // A file that a later commit removed is in the bundle all the same.
        let noise: Vec<u8> = (0..100_000u32).flat_map(|n| n.wrapping_mul(2_654_435_761).to_le_bytes()).collect();
        std::fs::write(root.join("noise"), &noise).unwrap();
        git(&env, &root, ["add", "."]).await.unwrap();
        commit(&env, &root, "noise").await;
        git(&env, &root, ["rm", "-q", "noise"]).await.unwrap();
        commit(&env, &root, "no noise").await;
        assert!(size().await > before + 50_000 + 100_000, "{} {before}", size().await);
    }

    /// Board #270: a merge of many branches names one commit, not each.
    #[tokio::test]
    async fn the_target_is_asked_for_the_newest_commits_only() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        let (root, live) = repository(&env, tmp.path(), "proj").await;
        let mut theirs = Vec::new();
        for n in 0..4 {
            // My commit on each of origin's commits, all merged into mine.
            theirs.push(git_text(&env, &root, ["rev-parse", "HEAD"]).await.unwrap());
            git(&env, &root, ["checkout", "-q", "-b", &format!("mine-{n}")]).await.unwrap();
            commit(&env, &root, &format!("mine {n}")).await;
            git(&env, &root, ["checkout", "-q", "main"]).await.unwrap();
            commit(&env, &root, &format!("theirs {n}")).await;
        }
        git(&env, &root, ["update-ref", "refs/remotes/origin/main", "main"]).await.unwrap();
        git(&env, &root, ["checkout", "-q", "mine-3"]).await.unwrap();
        git(&env, &root, ["merge", "-q", "--no-edit", "mine-0", "mine-1", "mine-2"]).await.unwrap();
        let work = gather(&env, "alpha", "fix", "1", &live).await.unwrap();
        assert_eq!((work.bundle, &work.base), (true, &vec![theirs[3].clone()]));
        let out = tmp.path().join("out");
        pack(&env, &work, &live.transcript, &out).await.unwrap();
        let there = tmp.path().join("there");
        git(&env, tmp.path(), ["clone", "-q", "-b", "main", root.to_str().unwrap(), there.to_str().unwrap()]).await.unwrap();
        git(&env, &there, ["bundle", "verify", out.join("commits.bundle").to_str().unwrap()]).await.unwrap();
    }

    /// Board #270: claude in a folder that a symlink leads to.
    #[tokio::test]
    async fn a_symlinked_folder_moves_as_its_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        let (root, mut live) = repository(&env, tmp.path(), "proj").await;
        std::fs::create_dir_all(root.join("crates/a")).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        live.cwd = link.join("crates").display().to_string();
        let line = |cwd: &Path| format!("{{\"type\":\"user\",\"cwd\":\"{}\"}}\n", cwd.display());
        let text = [&link, &link.join("crates/a"), &root, &tmp.path().join("elsewhere")].map(|p| line(p)).concat();
        std::fs::write(&live.transcript, &text).unwrap();
        // The account is in no line: nobody is asked for it.
        let env = Env::from([("PATH".to_string(), env["PATH"].clone()), ("HOME".into(), env["HOME"].clone())]);
        let work = gather(&env, "alpha", "fix", "1", &live).await.unwrap();
        assert_eq!((work.root.as_path(), work.inside.as_path()), (root.as_path(), Path::new("crates")));
        assert_eq!(work.aliases, [link.as_path()]);
        let roots: Vec<&Path> = [&work.root].into_iter().chain(&work.aliases).map(PathBuf::as_path).collect();
        let want = [Path::new("/b/x"), Path::new("/b/x/crates/a"), Path::new("/b/x"), &tmp.path().join("elsewhere")].map(line).concat();
        assert_eq!(relocate(&text, &roots, Path::new("/b/x")).unwrap(), want);
    }

    /// Board #270: one part that cannot be removed keeps no conversation from
    /// its owner, and the state stays for another `undo`.
    #[tokio::test]
    async fn undo_restores_the_conversations_when_the_worktree_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let env = env_in(tmp.path());
        let paths = Paths::at(tmp.path().join("etd"));
        let (repo, _) = repository(&env, tmp.path(), "proj").await;
        let tree = repo.with_file_name("proj-fix");
        let tip = git_text(&env, &repo, ["rev-parse", "HEAD"]).await.unwrap();
        let folder = tmp.path().join("projects/x");
        std::fs::create_dir_all(&folder).unwrap();
        let (transcript, renamed) = (folder.join("s.jsonl"), folder.join("s.jsonl.before-a1"));
        let write = |name: &str, text: &str| std::fs::write(folder.join(name), text).unwrap();
        write("other.jsonl", "(etd move a1)");
        let taken = Taken {
            work: Work { id: "a1".into(), tip, ..Default::default() },
            repo: repo.clone(),
            dir: tree.clone(),
            transcript: transcript.clone(),
            others: conversations(&transcript),
            branch: Some(("feature".into(), None)),
            renamed: vec![(renamed.clone(), transcript.clone())],
            ..Default::default()
        };
        add_worktree(&env, &taken).await.unwrap();
        git(&env, &repo, ["worktree", "lock", tree.to_str().unwrap()]).await.unwrap();
        write("s.jsonl", "arrived");
        write("s.jsonl.before-a1", "from before");
        // claude was stopped before it said the id of the copy.
        write("half.jsonl", "{\"type\":\"user\",\"message\":\"moved (etd move a1).\"}\n");
        write("new.jsonl", "of another session");
        config::write_json(&taken_file(&paths, "a1").unwrap(), &taken).unwrap();
        // The folder came twice.
        for name in ["move-a1", "move-a1 (2)", "move-a12", "out-a1"] {
            std::fs::create_dir_all(dir(&paths).join(name)).unwrap();
        }

        let e = undo(&paths, &env, "a1").await.unwrap_err();
        assert!(format!("{e:#}").contains("locked"), "{e:#}");
        assert_eq!(std::fs::read_to_string(&transcript).unwrap(), "from before");
        assert_eq!(conversations(&transcript).into_iter().collect::<Vec<_>>(), ["new.jsonl", "other.jsonl", "s.jsonl"]);
        assert!(!renamed.exists() && tree.exists());
        let mut left: Vec<_> = std::fs::read_dir(dir(&paths)).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["in-a1.json", "in-a1.lock", "move-a12", "out-a1"]);

        // Unlocked, and the folder is gone: git forgets it, with its branch.
        git(&env, &repo, ["worktree", "unlock", tree.to_str().unwrap()]).await.unwrap();
        std::fs::remove_dir_all(&tree).unwrap();
        std::fs::write(&transcript, "from before, and on").unwrap();
        let mut taken: Taken = config::read_json(&taken_file(&paths, "a1").unwrap()).unwrap().unwrap();
        taken.transcript = PathBuf::new();
        config::write_json(&taken_file(&paths, "a1").unwrap(), &taken).unwrap();
        undo(&paths, &env, "a1").await.unwrap();
        assert!(!git_text(&env, &repo, ["worktree", "list"]).await.unwrap().contains("proj-fix"));
        assert_eq!(git_text(&env, &repo, ["for-each-ref", "--format=%(refname)", "refs/heads"]).await.unwrap(), "refs/heads/main");
        assert!(!taken_file(&paths, "a1").unwrap().exists());
    }

    /// Board #270: claude's folder, its login and its trust are those of the
    /// environment that the step got.
    #[tokio::test]
    async fn claude_is_the_one_of_the_environment() {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = env_in(tmp.path());
        assert_eq!(board::claude_config(&env), Some(tmp.path().join(".claude.json")));
        env.insert("CLAUDE_CONFIG_DIR".into(), tmp.path().join("cc").display().to_string());
        assert_eq!(board::claude_config(&env), Some(tmp.path().join("cc/.claude.json")));
        crate::testing::script(tmp.path(), "claude", "echo \"{\\\"loggedIn\\\": true, \\\"orgId\\\": \\\"$CLAUDE_CONFIG_DIR\\\"}\"");
        env.insert("PATH".into(), format!("{}:{}", tmp.path().display(), env["PATH"]));
        assert_eq!(login(&env).await.unwrap(), Some(Some(env["CLAUDE_CONFIG_DIR"].clone())));
    }

    /// Board #270: E.T. for Mac has no etd on the PATH.
    #[test]
    fn a_step_finds_the_etd_that_runs_there() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("E.T.app");
        std::fs::create_dir(&bin).unwrap();
        let etd = bin.join("etd");
        crate::testing::script(&bin, "etd", "echo \"$#: $*\"");
        let sh = |path: &str| {
            let mut sh = std::process::Command::new("/bin/sh");
            let out = sh.args(["-c", &etd_script(&["move-in", "it's $HOME"])]).env_clear().env("PATH", path).env("ETD_EXE", &etd).output();
            String::from_utf8(out.unwrap().stdout).unwrap()
        };
        assert_eq!(sh("/nowhere"), "2: move-in it's $HOME\n");
        let path = tmp.path().join("bin");
        std::fs::create_dir(&path).unwrap();
        crate::testing::script(&path, "etd", "echo on the path");
        assert_eq!(sh(path.to_str().unwrap()), "on the path\n");
    }

    #[test]
    fn a_shell_with_its_own_language_gets_sh() {
        let shell = |shell: &str| login_shell(&Env::from([("SHELL".into(), shell.into()), ("PATH".into(), "/a b:/c".into())]), "cd x && y");
        assert_eq!(shell("/bin/zsh"), ("/bin/zsh".into(), "cd x && y".into()));
        assert_eq!(shell(""), ("/bin/sh".into(), "cd x && y".into()));
        assert_eq!(shell("/opt/homebrew/bin/fish"), ("/bin/sh".into(), "export PATH='/a b:/c'; cd x && y".into()));
    }

    /// A task that is revised can go on in another slot (Board #333).
    #[test]
    fn a_conversation_follows_its_agent_to_another_folder() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let (one, two) = (root.join("app-slot-1"), root.join("app-slot-2"));
        for dir in [&one, &two] {
            std::fs::create_dir(dir).unwrap();
        }
        let env = Env::from([("CLAUDE_CONFIG_DIR".into(), root.join("claude").display().to_string())]);
        let file = |dir: &Path| root.join("claude/projects").join(project_folder(dir)).join("s-1.jsonl");
        assert!(conversation_to(&env, "s-1", &two).is_err(), "there is none");
        let results = file(&one).with_extension("").join("tool-results");
        std::fs::create_dir_all(&results).unwrap();
        std::fs::write(results.join("long.txt"), "long").unwrap();
        std::fs::write(file(&one), format!("{{\"type\":\"mode\"}}\n{{\"type\":\"user\",\"cwd\":\"{}\"}}\n", one.display())).unwrap();

        assert_eq!(conversation_to(&env, "s-1", &one).unwrap(), None, "it is there");
        assert_eq!(conversation_to(&env, "s-1", &two).unwrap(), Some(one.clone()));
        let text = std::fs::read_to_string(file(&two)).unwrap();
        assert!(text.contains(&format!("\"cwd\":\"{}\"", two.display())) && !text.contains("slot-1"), "{text}");
        assert_eq!(std::fs::read_to_string(file(&two).with_extension("").join("tool-results/long.txt")).unwrap(), "long");
        assert!(!file(&one).exists(), "one conversation, one place");
        // And back.
        assert_eq!(conversation_to(&env, "s-1", &one).unwrap(), Some(two));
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
        assert_eq!(relocate(text, &[Path::new("/a/etd")], Path::new("/b/x")).unwrap(), want);
    }

    /// Board #270: each look reads what is new, and a line only when it is
    /// whole.
    #[test]
    fn an_answer_counts_only_after_the_prompt() {
        use std::io::Write;
        let old = r#"{"type":"assistant","message":{}}"#;
        let ask = r#"{"type":"user","message":{"content":"moved (etd move 12)"}}"#;
        let error = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"content":[{"type":"text","text":"Usage limit"}]}}"#;
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("t.jsonl");
        std::fs::write(&file, "").unwrap();
        let mut answers = Answers::new(marker("12"));
        let mut look = |more: &str| {
            std::fs::OpenOptions::new().append(true).open(&file).unwrap().write_all(more.as_bytes()).unwrap();
            let said = answers.look(&file).unwrap().cloned();
            (said, answers.at == std::fs::metadata(&file).unwrap().len())
        };
        assert_eq!(look(&format!("{old}\n")), (None, true));
        let (start, end) = ask.split_at(20);
        assert_eq!(look(start), (None, false), "half a line");
        assert_eq!(look(&format!("{end}\n")), (None, true));
        let limit = Some(Err("Usage limit".to_string()));
        assert_eq!(look(&format!("{error}\n")), (limit.clone(), true));
        assert_eq!(look(""), (limit, true));
        assert_eq!(look(&format!("{old}\n{error}\n")), (Some(Ok(())), true), "an answer stays");

        // What was read is not read again: it could be anything now.
        let size = std::fs::metadata(&file).unwrap().len() as usize;
        std::fs::write(&file, " ".repeat(size)).unwrap();
        assert_eq!(look(""), (Some(Ok(())), true));
        // Another conversation, or a shorter one: from its start.
        let other = tmp.path().join("other.jsonl");
        std::fs::write(&other, format!("{ask}\n")).unwrap();
        assert_eq!(answers.look(&other).unwrap(), None);
        std::fs::write(&other, format!("{ask}\n{old}\n")).unwrap();
        assert_eq!(answers.look(&other).unwrap(), Some(&Ok(())));
        std::fs::write(&other, format!("{old}\n")).unwrap();
        assert_eq!(answers.look(&other).unwrap(), None);
    }

    #[test]
    fn the_last_owner_of_a_transcript() {
        let line = |org: &str| format!(r#"{{"type":"session-owner","accountUuid":"a","organizationUuid":"{org}","via":"login"}}"#);
        assert_eq!(org_of(&[line("one"), line("two"), "{}".into()].join("\n")).as_deref(), Some("two"));
        assert_eq!(org_of("{}"), None);
    }
}
