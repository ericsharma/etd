//! Checkout slots: worktrees `~/<repo>-slot-<n>` that stay (Board #333).
//!
//! A checkout belongs to an agent that runs, not to a task. An agent takes a
//! free slot, which then moves to origin's main (or to the task's branch); the
//! slot is free again when the agent's process ends. What git ignores stays in
//! it, so the next agent does not build everything again, and a machine has as
//! many builds as it has agents at work, not as many as it had tasks. (One
//! worktree per task: nine full builds, 158 GB, on trigkey on 2026-12-26.)
//!
//! Nothing is lost when a slot goes to the next agent: changes that are not
//! committed, and commits that no branch has, go to a branch `wip/…` first.
//! A slot where that cannot be done is left alone.
//!
//! Who has a slot is in its own git folder (`etd-slot.json`): a process, by
//! its pid and its start, so a crash or a power loss frees it too.
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use super::git::{git, has, lands_on, on_origin, remote_git, remote_git_in, trunks};
use crate::config::{self, FileLock, Paths};
use crate::group::unless_ended;
use crate::retention::{self, DAY};

/// A slot with more in it (bytes) loses what git ignores before its next
/// agent: a build tool such as cargo never removes its old files.
const FULL: u64 = 20_000_000_000;

/// A free slot that nobody used for so long goes (`clean`).
const IDLE: u64 = 3 * DAY;

/// How long an agent that was just ended may take to be gone.
const ENDING: Duration = Duration::from_secs(10);

/// The first checkout of a submodule is a clone.
const SUBMODULES: Duration = Duration::from_secs(300);

/// In the slot's git folder (`.git/worktrees/<name>/`): its `Holder`.
const RECORD: &str = "etd-slot.json";

/// The process that has a slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Holder {
    /// Its manymux session (`task-12`), for people and for `wip/` branches.
    who: String,
    pid: u32,
    /// `started(pid)`: another process can get the same pid later.
    started: String,
}

impl Holder {
    pub(crate) fn new(who: &str, pid: u32) -> anyhow::Result<Holder> {
        let started = started(pid).with_context(|| format!("no process {pid}"))?;
        Ok(Holder { who: who.to_string(), pid, started })
    }

    fn alive(&self) -> bool {
        started(self.pid).as_deref() == Some(&self.started)
    }

    fn same(&self, other: &Holder) -> bool {
        self.pid == other.pid && self.started == other.started
    }
}

/// When process `pid` began, in words that stay the same while it runs. On
/// Linux not from `ps`: it works the time out from the clock, and a clock that
/// is set would make a new process of it.
#[cfg(target_os = "linux")]
fn started(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name, in brackets, can hold spaces and brackets.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    // Ended, but its parent did not ask yet.
    fields.next().filter(|state| *state != "Z")?;
    let ticks = fields.nth(18)?;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    Some(format!("{ticks} {}", boot.trim()))
}

#[cfg(not(target_os = "linux"))]
fn started(pid: u32) -> Option<String> {
    let out = Command::new("ps")
        .envs([("LC_ALL", "C"), ("TZ", "UTC")])
        .args(["-o", "stat=", "-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (state, at) = text.split_once(char::is_whitespace)?;
    (!state.starts_with('Z')).then(|| at.trim().to_string())
}

/// The Claude Code that runs this command (its Bash tool, a hook).
pub(crate) fn claude_above() -> Option<u32> {
    let out = Command::new("ps").args(["-A", "-o", "pid=", "-o", "ppid=", "-o", "comm="]).output().ok()?;
    claude_in(&String::from_utf8_lossy(&out.stdout), std::process::id())
}

/// The nearest process above `pid` in `table` (`pid ppid name`) that is
/// claude by its name; else the nearest that is no shell (claude from npm can
/// have the name `node`).
fn claude_in(table: &str, pid: u32) -> Option<u32> {
    const SHELLS: [&str; 9] = ["sh", "bash", "zsh", "dash", "fish", "ksh", "env", "timeout", "etd"];
    let row = |of: u32| {
        table.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            let (pid, parent) = (words.next()?.parse::<u32>().ok()?, words.next()?.parse::<u32>().ok()?);
            let name = words.collect::<Vec<_>>().join(" ");
            let name = name.rsplit('/').next().unwrap_or_default().trim_start_matches(['.', '-']).to_string();
            (pid == of).then_some((parent, name))
        })
    };
    let (mut at, mut other) = (row(pid)?.0, None);
    for _ in 0..64 {
        let Some((parent, name)) = row(at).filter(|_| at > 1) else { break };
        if name.starts_with("claude") {
            return Some(at);
        }
        if other.is_none() && !SHELLS.contains(&name.as_str()) {
            other = Some(at);
        }
        at = parent;
    }
    other
}

/// `git <args>` in `dir`; else what git said.
fn run(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    run_with(dir, args, &[])
}

fn run_with(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> anyhow::Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).envs(env.iter().copied()).output().context("git")?;
    if !out.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// The main checkout of the repository that `dir` is in.
fn main_of(dir: &Path) -> anyhow::Result<PathBuf> {
    let common = PathBuf::from(run(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?);
    match common.parent() {
        Some(main) if common.ends_with(".git") => Ok(main.to_path_buf()),
        _ => bail!("{}: a repository with no checkout of its own", common.display()),
    }
}

/// One at a time in a repository: who takes, leaves or removes a slot.
fn lock_file(repo: &Path) -> PathBuf {
    repo.join(".git/etd-slots")
}

/// `<repo>-slot-<n>` next to `repo`.
fn slot_dir(repo: &Path, n: u32) -> PathBuf {
    let name = repo.file_name().unwrap_or_default().to_string_lossy();
    repo.with_file_name(format!("{name}-slot-{n}"))
}

/// The number of the slot of `repo` in `dir`, if it is one.
fn number(repo: &Path, dir: &Path) -> Option<u32> {
    let n = dir.file_name()?.to_str()?.rsplit_once("-slot-")?.1.parse().ok()?;
    (slot_dir(repo, n) == dir).then_some(n)
}

struct Slot {
    n: u32,
    dir: PathBuf,
    /// Its own folder in the repository's `.git`.
    git: PathBuf,
    /// Also while a rebase of it is not finished: HEAD is on no branch then.
    branch: Option<String>,
}

/// The slots of `repo`, by number.
fn slots(repo: &Path) -> anyhow::Result<Vec<Slot>> {
    let list = run(repo, &["worktree", "list", "--porcelain"])?;
    let mut out = vec![];
    for tree in list.split("\n\n") {
        let field = |name: &str| tree.lines().find_map(|l| l.strip_prefix(name));
        let Some(dir) = field("worktree ").map(PathBuf::from) else { continue };
        let Some(n) = number(repo, &dir) else { continue };
        let Some(git) = git_folder(&dir) else { continue };
        let rebased = ["rebase-merge", "rebase-apply"].iter().find_map(|f| std::fs::read_to_string(git.join(f).join("head-name")).ok());
        let rebased = rebased.as_deref().and_then(|name| name.trim().strip_prefix("refs/heads/"));
        let branch = field("branch refs/heads/").or(rebased).map(String::from);
        out.push(Slot { n, dir, git, branch });
    }
    out.sort_by_key(|s| s.n);
    Ok(out)
}

/// The git folder of the worktree `dir`.
fn git_folder(dir: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(dir.join(".git")).ok()?;
    Some(dir.join(text.trim().strip_prefix("gitdir:")?.trim()))
}

impl Slot {
    /// Who had it last.
    fn record(&self) -> Option<Holder> {
        serde_json::from_slice(&std::fs::read(self.git.join(RECORD)).ok()?).ok()
    }

    /// Who has it.
    fn holder(&self) -> Option<Holder> {
        self.record().filter(Holder::alive)
    }

    fn hold(&self, holder: &Holder) -> anyhow::Result<()> {
        config::write_json(&self.git.join(RECORD), holder)
    }

    fn changed(&self) -> anyhow::Result<bool> {
        Ok(!run(&self.dir, &["status", "--porcelain", "--untracked-files=normal"])?.is_empty())
    }

    /// It has commits that no branch has, here or on origin.
    fn loose(&self) -> anyhow::Result<bool> {
        Ok(!run(&self.dir, &["rev-list", "--max-count=1", "HEAD", "--not", "--branches", "--remotes", "--tags"])?.is_empty())
    }

    /// Its last agent left work in it that is nowhere else.
    fn unsaved(&self) -> anyhow::Result<bool> {
        Ok(self.changed()? || self.loose()?)
    }

    /// `holder`, which wants `branch`, was at work here: it goes on where it was.
    fn is_of(&self, branch: Option<&str>, holder: &Holder) -> bool {
        match branch {
            Some(_) => self.branch.as_deref() == branch,
            None => self.record().is_some_and(|r| {
                // A task has its number for good; another session's name can be a new one's.
                r.same(holder) || (r.who == holder.who && r.who.starts_with("task-") && self.unsaved().unwrap_or(false))
            }),
        }
    }

    /// Puts what is nowhere else on a new branch `wip/<who>-<time>`, and says
    /// which. Afterwards nothing in the slot can be lost. An error: something
    /// is still only here.
    fn save(&self) -> anyhow::Result<Option<String>> {
        self.submodules_saved()?;
        let changed = self.changed()?;
        if !changed && !self.loose()? {
            return Ok(None);
        }
        let commit = if changed { self.commit_all()? } else { "HEAD".into() };
        let who = self.record().map(|r| r.who).unwrap_or_default();
        let who: String = who.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect();
        let who = if who.is_empty() { format!("slot-{}", self.n) } else { who };
        let branch = format!("wip/{who}-{}", config::now_secs());
        run(&self.dir, &["branch", "--no-track", &branch, &commit])?;
        if changed {
            run(&self.dir, &["reset", "--quiet", "--hard"])?;
            run(&self.dir, &["clean", "--quiet", "-fd"])?;
            // A submodule can be at another commit still: the next agent's checkout sets it.
            let left = run(&self.dir, &["status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=all"])?;
            if !left.is_empty() {
                bail!("these changes stay in it: {left}");
            }
        }
        Ok(Some(branch))
    }

    /// A commit with all changes and new files, on top of HEAD. With an index
    /// of its own: the slot stays as it is. No hook runs, and nothing asks for
    /// a signature.
    fn commit_all(&self) -> anyhow::Result<String> {
        let index = self.git.join("etd-wip-index");
        crate::check::copy_index(&self.git.join("index"), &index).context("copy the index")?;
        let env = [
            ("GIT_INDEX_FILE", index.to_str().context("a path that is not text")?),
            ("GIT_AUTHOR_NAME", "etd"),
            ("GIT_AUTHOR_EMAIL", "etd@localhost"),
            ("GIT_COMMITTER_NAME", "etd"),
            ("GIT_COMMITTER_EMAIL", "etd@localhost"),
        ];
        // Of a repository inside this one, a commit has only the name of its commit.
        let repositories = |list: String| -> Vec<String> {
            let inner = list.lines().filter(|l| l.starts_with("160000 ")).filter_map(|l| Some(l.split_once('\t')?.1.to_string()));
            inner.collect()
        };
        let made = (|| {
            run_with(&self.dir, &["add", "--all"], &env)?;
            let known = repositories(run(&self.dir, &["ls-tree", "-r", "--full-tree", "HEAD"])?);
            let now = repositories(run_with(&self.dir, &["ls-files", "--stage"], &env)?);
            if let Some(new) = now.iter().find(|path| !known.contains(path)) {
                bail!("{new} is a repository of its own");
            }
            let tree = run_with(&self.dir, &["write-tree"], &env)?;
            let text = format!("wip: not committed in {} when its agent ended", self.dir.display());
            run_with(&self.dir, &["-c", "commit.gpgSign=false", "commit-tree", &tree, "-p", "HEAD", "-m", &text], &env)
        })();
        let _ = std::fs::remove_file(&index);
        made
    }

    /// An error if a submodule has work that its own origin does not have: a
    /// commit here cannot hold that.
    fn submodules_saved(&self) -> anyhow::Result<()> {
        if !self.dir.join(".gitmodules").exists() {
            return Ok(());
        }
        let look = "git status --porcelain && git rev-list --max-count=1 HEAD --branches --not --remotes --tags && \
                    { git rev-parse --quiet --verify refs/stash || true; }";
        if run(&self.dir, &["submodule", "--quiet", "foreach", "--recursive", look])?.is_empty() {
            return Ok(());
        }
        bail!("a submodule has work that is not on its origin")
    }

    /// Ends a rebase or a merge that its last agent did not finish (`save`
    /// has what it made): git switches to no branch before that.
    fn quit(&self) {
        for what in ["rebase", "am", "cherry-pick", "revert", "merge"] {
            let _ = run(&self.dir, &[what, "--quit"]);
        }
    }

    /// Nobody has it, nobody used it for `age` seconds.
    fn idle(&self, age: u64, now: u64) -> bool {
        let used = [RECORD, "index", "HEAD"].map(|f| self.git.join(f));
        self.holder().is_none() && used.iter().filter(|f| f.exists()).all(|f| retention::untouched(f, age, now))
    }
}

/// `dir` and all in it take more than `limit` bytes of the disk.
fn over(dir: &Path, limit: u64) -> bool {
    let (mut total, mut folders) = (0, vec![dir.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        for (_, path) in retention::entries(&folder) {
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            total += meta.blocks() * 512;
            if total > limit {
                return true;
            }
            if meta.is_dir() {
                folders.push(path);
            }
        }
    }
    false
}

/// A slot that `take` gave.
#[derive(Debug)]
pub(crate) struct Taken {
    pub(crate) dir: PathBuf,
    /// The branch of origin that it starts from; None: no origin.
    pub(crate) base: Option<String>,
    /// Why origin was not fetched: the slot can start from an old main.
    pub(crate) old: Option<String>,
    /// What the agent must know, a sentence each.
    pub(crate) notes: Vec<String>,
}

/// `holder` left work in a slot of `repo`, on no branch.
pub(crate) fn has_work_of(repo: &Path, holder: &Holder) -> bool {
    slots(repo).is_ok_and(|all| all.iter().any(|s| s.is_of(None, holder)))
}

/// A slot of the repository that `dir` is in, for `holder`: on `branch` (a new
/// one starts from origin's main), else on no branch, where the work in `dir`
/// lands (`lands_on`). Its own again if it was at work in one and that is
/// still as it left it.
pub(crate) async fn take(dir: &Path, branch: Option<&str>, holder: &Holder) -> anyhow::Result<Taken> {
    let repo = main_of(dir)?;
    let old = match git(&repo, &["remote", "get-url", "origin"])?.is_some() {
        true => remote_git(&repo, &["fetch", "--quiet", "origin"]).await.err(),
        false => None,
    };
    let base = match branch {
        Some(_) => trunks(&repo).into_iter().find(|t| has(&repo, &on_origin(t)).unwrap_or(false)),
        None => lands_on(dir),
    };
    let lock = FileLock::take(&lock_file(&repo))?;
    // Of slots that someone removed by hand.
    run(&repo, &["worktree", "prune"])?;
    let all = slots(&repo)?;
    if let Some(own) = all.iter().find(|s| s.is_of(branch, holder)) {
        let until = tokio::time::Instant::now() + ENDING;
        while let Some(other) = own.holder().filter(|h| !h.same(holder)) {
            if tokio::time::Instant::now() >= until {
                bail!("{} is at work in {} (pid {})", other.who, own.dir.display(), other.pid);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        own.hold(holder)?;
        return Ok(Taken { dir: own.dir.clone(), base, old, notes: vec![] });
    }

    let start = match &base {
        Some(base) => on_origin(base),
        None => run(&repo, &["rev-parse", "HEAD"])?,
    };
    let saved = |slot: &&Slot| slot.save().inspect_err(|e| eprintln!("{} stays as it is: {e:#}", slot.dir.display())).is_ok();
    let dir = match all.iter().filter(|s| s.holder().is_none()).find(saved) {
        Some(slot) => {
            slot.quit();
            if over(&slot.dir, FULL) {
                run(&slot.dir, &["clean", "--quiet", "-fdX"])?;
            }
            slot.dir.clone()
        }
        None => {
            let dir = (1..).map(|n| slot_dir(&repo, n)).find(|d| !d.exists()).expect("a free number");
            let path = dir.to_str().context("a path that is not text")?;
            run(&repo, &["worktree", "add", "--quiet", "--detach", path, &start])?;
            dir
        }
    };
    let slot = slots(&repo)?.into_iter().find(|s| s.dir == dir).context("the slot is not a worktree")?;
    slot.hold(holder)?;
    match branch {
        Some(b) if has(&repo, &format!("refs/heads/{b}"))? => run(&dir, &["switch", "--quiet", b])?,
        // No upstream: a plain `git push` there must not aim at main.
        Some(b) => run(&dir, &["switch", "--quiet", "--no-track", "-c", b, &start])?,
        None => run(&dir, &["switch", "--quiet", "--detach", &start])?,
    };
    // It has the slot: others need not wait for a clone.
    drop(lock);
    let mut notes = vec![];
    if dir.join(".gitmodules").exists() {
        let update = ["submodule", "update", "--init", "--recursive", "--quiet"];
        if let Err(why) = remote_git_in(&dir, &update, SUBMODULES).await {
            notes.push(format!("Its submodules are not checked out ({why}): `git submodule update --init --recursive`."));
        }
    }
    let saved = run(&repo, &["for-each-ref", "--format=%(refname:short)", &format!("refs/heads/wip/{}-*", holder.who)])?;
    // Another session can have had that name before; a task's number is its own.
    if !saved.is_empty() && holder.who.starts_with("task-") {
        let saved = saved.lines().collect::<Vec<_>>().join(", ");
        notes.push(format!("An earlier session of yours left work that was not committed. etd kept it on {saved}: look at it first."));
    }
    Ok(Taken { dir, base, old, notes })
}

/// The slot that `dir` is in, and its repository.
fn slot_of(dir: &Path) -> anyhow::Result<(PathBuf, Slot)> {
    let repo = main_of(dir)?;
    let root = PathBuf::from(run(dir, &["rev-parse", "--show-toplevel"])?);
    let slot = slots(&repo)?.into_iter().find(|s| s.dir == root);
    Ok((repo, slot.with_context(|| format!("{} is not a slot", root.display()))?))
}

/// `holder` is done with its slot `dir`.
fn free(dir: &Path, holder: &Holder) -> anyhow::Result<PathBuf> {
    let (repo, slot) = slot_of(dir)?;
    let _lock = FileLock::take(&lock_file(&repo))?;
    match slot.holder() {
        Some(other) if !other.same(holder) => bail!("{} has {} (pid {})", other.who, slot.dir.display(), other.pid),
        // The record says whose work is still in it: only the process goes.
        Some(own) => slot.hold(&Holder { pid: 0, started: String::new(), ..own })?,
        None => {}
    }
    Ok(slot.dir)
}

/// The closed task's `branch` is to be removed: its slot goes to origin's
/// main. An error, and nothing changes, when something in it could be lost.
fn leave(dir: &Path, branch: &str) -> anyhow::Result<()> {
    let repo = main_of(dir)?;
    let _lock = FileLock::take(&lock_file(&repo))?;
    // Read under the lock: another task may have the slot by now.
    let Some(slot) = slots(&repo)?.into_iter().find(|s| s.branch.as_deref() == Some(branch)) else { return Ok(()) };
    if let Some(holder) = slot.holder() {
        bail!("{} is at work in {}", holder.who, slot.dir.display());
    }
    if slot.changed()? {
        bail!("{} has changes that are not committed", slot.dir.display());
    }
    run(&slot.dir, &["switch", "--quiet", "--detach"])?;
    Ok(())
}

/// A claude started in a slot by other means than `take` (the owner goes on
/// with a session there): it has the slot from now on, if nobody has. From a
/// hook: it waits for nothing.
pub(crate) fn hold_here(cwd: &Path, who: &str) {
    let named = cwd.ancestors().any(|d| d.file_name().is_some_and(|n| n.to_string_lossy().contains("-slot-")));
    if !named {
        return;
    }
    let hold = || {
        let (repo, slot) = slot_of(cwd)?;
        if let Some(_lock) = FileLock::try_take(&lock_file(&repo))? {
            if slot.holder().is_none() {
                slot.hold(&Holder::new(who, claude_above().context("no claude above")?)?)?;
            }
        }
        anyhow::Ok(())
    };
    if let Err(e) = hold() {
        tracing::debug!("slot of {}: {e:#}", cwd.display());
    }
}

/// Removes the slots of the home folder's repositories that nobody used for
/// `IDLE`, with their builds; what is only in them is saved first.
pub(crate) fn clean(_: &Paths, now: u64) -> anyhow::Result<usize> {
    clean_in(&dirs::home_dir().context("no home directory")?, IDLE, now)
}

fn clean_in(home: &Path, idle: u64, now: u64) -> anyhow::Result<usize> {
    let mut removed = 0;
    for (_, repo) in retention::entries(home) {
        let trees = repo.join(".git/worktrees");
        if !retention::entries(&trees).any(|(name, _)| name.contains("-slot-")) {
            continue;
        }
        let Some(_lock) = FileLock::try_take(&lock_file(&repo))? else { continue };
        for slot in slots(&repo)?.iter().filter(|s| s.idle(idle, now)) {
            let gone = slot.save().and_then(|_| {
                let dir = slot.dir.to_str().context("a path that is not text")?;
                // `--force`: git removes no worktree with a submodule without it.
                run(&repo, &["worktree", "remove", "--force", dir])
            });
            match gone {
                Ok(_) => removed += 1,
                Err(e) => tracing::warn!("{} stays: {e:#}", slot.dir.display()),
            }
        }
    }
    Ok(removed)
}

pub const USAGE: &str = "usage:
  etd slot take [<repository>]  a checkout of your own, at origin's main with no branch: prints its
                                folder (~/<repo>-slot-<n>). Yours until your session ends
  etd slot free [<folder>]      you are done with it
  etd slot [list]               the slots of this repository, and who has them

Slots stay, with their build folders, and go from one agent to the next. Work that an agent left
in one without a commit is kept on a branch wip/… first.";

/// `etd slot …`, in a repository.
pub async fn cli(args: &[&str]) -> anyhow::Result<()> {
    let here = || std::env::current_dir().context("no current folder");
    let me = || {
        let who = std::env::var("MM_SESSION").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "claude".into());
        Holder::new(&who, claude_above().context("run it from an agent's shell: no agent runs this command")?)
    };
    match args {
        ["take", rest @ ..] if rest.len() <= 1 => {
            let (dir, me) = (rest.first().map_or_else(here, |r| Ok(r.into()))?, me()?);
            let taken = unless_ended(take(&dir, None, &me)).await?;
            if let Some(why) = taken.old {
                eprintln!("origin was not fetched ({why}): the slot can be at an old main");
            }
            taken.notes.iter().for_each(|note| eprintln!("{note}"));
            println!("{}", taken.dir.display());
        }
        ["free", rest @ ..] if rest.len() <= 1 => {
            let dir = free(&rest.first().map_or_else(here, |r| Ok(r.into()))?, &me()?)?;
            println!("{} is free", dir.display());
        }
        [] | ["list"] => {
            let all = slots(&main_of(&here()?)?)?;
            if all.is_empty() {
                println!("no slots");
            }
            for slot in all {
                let who = slot.holder().map_or_else(|| "free".to_string(), |h| format!("{} (pid {})", h.who, h.pid));
                println!("{}  {who}  {}", slot.dir.display(), slot.branch.as_deref().unwrap_or("no branch"));
            }
        }
        // Run by etd when a task is closed, not by people: not in the usage text.
        ["leave", dir, branch] => leave(Path::new(dir), branch)?,
        _ => bail!("{USAGE}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::testing::git as sh;
    use super::*;

    /// `~/app`, a clone of `origin` with one commit; it ignores `target`.
    struct Home {
        dir: tempfile::TempDir,
        agents: Vec<std::process::Child>,
    }

    impl Home {
        fn new() -> Home {
            let home = Home { dir: tempfile::tempdir().unwrap(), agents: vec![] };
            let (origin, app) = (home.at("origin"), home.at("app"));
            std::fs::create_dir(&origin).unwrap();
            sh(&origin, &["init", "-q", "--bare", "-b", "main"]);
            sh(home.dir.path(), &["clone", "-q", origin.to_str().unwrap(), app.to_str().unwrap()]);
            std::fs::write(app.join(".gitignore"), "target\n").unwrap();
            std::fs::write(app.join("a"), "one\n").unwrap();
            sh(&app, &["add", "."]);
            sh(&app, &["commit", "-q", "-m", "one"]);
            sh(&app, &["push", "-q", "origin", "HEAD:main"]);
            home
        }

        fn at(&self, name: &str) -> PathBuf {
            // As git prints it (`/tmp` is a link on macOS).
            self.dir.path().canonicalize().unwrap().join(name)
        }

        /// A process that stands for an agent.
        fn agent(&mut self, who: &str) -> Holder {
            let child = Command::new("sleep").arg("600").spawn().unwrap();
            let holder = Holder::new(who, child.id()).unwrap();
            self.agents.push(child);
            holder
        }

        fn ends(&mut self, holder: &Holder) {
            let child = self.agents.iter_mut().find(|c| c.id() == holder.pid).unwrap();
            child.kill().unwrap();
            child.wait().unwrap();
        }

        async fn take(&self, branch: Option<&str>, holder: &Holder) -> Taken {
            let taken = take(&self.at("app"), branch, holder).await.unwrap();
            assert_eq!(taken.old, None);
            taken
        }

        fn head(&self, dir: &Path) -> String {
            run(dir, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap()
        }

        fn wip(&self) -> Vec<String> {
            let refs = run(&self.at("app"), &["for-each-ref", "--format=%(refname:short)", "refs/heads/wip"]).unwrap();
            refs.lines().map(String::from).collect()
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            for child in &mut self.agents {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[tokio::test]
    async fn one_task_after_the_other_has_the_same_folder_and_its_build() {
        let mut home = Home::new();
        let one = home.agent("task-1");
        let slot = home.take(Some("task-1"), &one).await.dir;
        assert_eq!((slot.clone(), home.head(&slot).as_str()), (home.at("app-slot-1"), "task-1"));
        std::fs::create_dir(slot.join("target")).unwrap();
        std::fs::write(slot.join("target/build"), "built").unwrap();
        std::fs::write(slot.join("a"), "of task 1\n").unwrap();
        sh(&slot, &["commit", "-q", "-am", "task 1"]);

        // Two at once: the second has its own.
        let two = home.agent("task-2");
        let second = home.take(Some("task-2"), &two).await.dir;
        assert_eq!(second, home.at("app-slot-2"));

        // Main moved on, and #1's agent ended: #3 has its folder, at main.
        std::fs::write(home.at("app").join("b"), "two\n").unwrap();
        sh(&home.at("app"), &["add", "."]);
        sh(&home.at("app"), &["commit", "-q", "-m", "two"]);
        sh(&home.at("app"), &["push", "-q", "origin", "HEAD:main"]);
        home.ends(&one);
        let three = home.agent("task-3");
        let third = home.take(Some("task-3"), &three).await;
        assert_eq!((&third.dir, home.head(&slot).as_str()), (&slot, "task-3"));
        assert_eq!(std::fs::read_to_string(slot.join("a")).unwrap(), "one\n", "not #1's work");
        assert!(slot.join("b").exists(), "from origin's main as it is now");
        assert!(slot.join("target/build").exists(), "the build stays");
        assert!(third.notes.is_empty() && home.wip().is_empty(), "nothing was left: {:?}", third.notes);

        // #1 is revised: on its branch, in the slot that is free.
        home.ends(&two);
        let again = home.agent("task-1");
        assert_eq!(home.take(Some("task-1"), &again).await.dir, second);
        assert_eq!(std::fs::read_to_string(second.join("a")).unwrap(), "of task 1\n");
    }

    #[tokio::test]
    async fn work_that_was_not_committed_is_kept_on_a_branch() {
        let mut home = Home::new();
        let one = home.agent("task-1");
        let slot = home.take(None, &one).await.dir;
        assert_eq!(home.head(&slot), "HEAD", "on no branch");
        // A commit that is not pushed, a change, a new file.
        std::fs::write(slot.join("a"), "committed\n").unwrap();
        sh(&slot, &["commit", "-q", "-am", "loose"]);
        std::fs::write(slot.join("a"), "changed\n").unwrap();
        std::fs::write(slot.join("new"), "new\n").unwrap();
        home.ends(&one);

        // Started again before another needed the slot: as it left it.
        let again = home.agent("task-1");
        assert!(has_work_of(&home.at("app"), &again));
        assert_eq!(home.take(None, &again).await.dir, slot);
        assert_eq!(std::fs::read_to_string(slot.join("a")).unwrap(), "changed\n");
        assert!(home.wip().is_empty());
        home.ends(&again);

        // Another one has it now: clean, at main, and nothing is lost.
        let two = home.agent("task-2");
        let taken = home.take(None, &two).await;
        assert_eq!(taken.dir, slot);
        assert!(taken.notes.is_empty(), "not #2's: {:?}", taken.notes);
        assert_eq!(std::fs::read_to_string(slot.join("a")).unwrap(), "one\n");
        assert!(!slot.join("new").exists());
        let [wip] = &home.wip()[..] else { panic!("{:?}", home.wip()) };
        assert!(wip.starts_with("wip/task-1-"), "{wip}");
        assert_eq!(run(&slot, &["show", &format!("{wip}:a")]).unwrap(), "changed");
        assert_eq!(run(&slot, &["show", &format!("{wip}:new")]).unwrap(), "new");
        assert_eq!(run(&slot, &["log", "-1", "--format=%s", &format!("{wip}~1")]).unwrap(), "loose");

        // #1 hears where its work is.
        let one = home.agent("task-1");
        let taken = home.take(None, &one).await;
        assert!(taken.dir != slot && taken.notes.iter().any(|n| n.contains(wip.as_str())), "{taken:?}");
    }

    /// D6: a slot has origin's main, and nothing that another agent committed
    /// in the owner's checkout and did not push.
    #[tokio::test]
    async fn a_slot_starts_from_origins_main() {
        let mut home = Home::new();
        let app = home.at("app");
        std::fs::write(app.join("not-pushed"), "x\n").unwrap();
        sh(&app, &["add", "."]);
        sh(&app, &["commit", "-q", "-m", "not pushed"]);
        let one = home.agent("task-1");
        let taken = home.take(Some("task-1"), &one).await;
        assert!(taken.base.as_deref() == Some("main") && !taken.dir.join("not-pushed").exists(), "{taken:?}");
        assert!(run(&taken.dir, &["rev-parse", "@{u}"]).is_err(), "a plain push must not aim at main");
        // Origin does not answer: from the main it knows, and it says so.
        sh(&app, &["remote", "set-url", "origin", home.at("nowhere").to_str().unwrap()]);
        let two = home.agent("task-2");
        let taken = take(&app, None, &two).await.unwrap();
        assert!(taken.old.is_some() && taken.dir.join("a").exists(), "{taken:?}");
        // No origin: from the checkout's HEAD.
        sh(&app, &["remote", "remove", "origin"]);
        let three = home.agent("task-3");
        let taken = home.take(Some("task-3"), &three).await;
        assert!(taken.base.is_none() && taken.dir.join("not-pushed").exists(), "{taken:?}");
    }

    /// Its agent ended in the middle of a rebase with a conflict.
    #[tokio::test]
    async fn an_unfinished_rebase_waits_for_its_task_and_stops_no_other() {
        let mut home = Home::new();
        let (app, one) = (home.at("app"), home.agent("task-1"));
        let slot = home.take(Some("task-1"), &one).await.dir;
        std::fs::write(slot.join("a"), "of task 1\n").unwrap();
        sh(&slot, &["commit", "-q", "-am", "task 1"]);
        std::fs::write(app.join("a"), "main\n").unwrap();
        sh(&app, &["commit", "-q", "-am", "main"]);
        sh(&app, &["push", "-q", "origin", "HEAD:main"]);
        assert!(run_with(&slot, &["rebase", "-q", "origin/main"], &[("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@t")]).is_err());
        assert_eq!(home.head(&slot), "HEAD");
        home.ends(&one);

        let again = home.agent("task-1");
        assert_eq!(home.take(Some("task-1"), &again).await.dir, slot, "as it left it");
        assert!(run(&slot, &["status"]).unwrap().contains("rebas"));
        home.ends(&again);

        let two = home.agent("task-2");
        assert_eq!(home.take(Some("task-2"), &two).await.dir, slot);
        assert_eq!(run(&slot, &["status", "--porcelain"]).unwrap(), "");
        assert!(!run(&slot, &["status"]).unwrap().contains("rebas"));
        assert_eq!(run(&slot, &["show", "task-1:a"]).unwrap(), "of task 1", "its branch is as it was");
        assert_eq!(home.wip().len(), 1);
    }

    /// `git submodule` of a folder needs a permission since git 2.38.1.
    #[tokio::test]
    async fn work_in_a_submodule_keeps_the_slot() {
        let mut home = Home::new();
        let (app, lib) = (home.at("app"), home.at("lib"));
        sh(home.dir.path(), &["clone", "-q", home.at("origin").to_str().unwrap(), lib.to_str().unwrap()]);
        sh(&app, &["-c", "protocol.file.allow=always", "submodule", "--quiet", "add", lib.to_str().unwrap(), "lib"]);
        sh(&app, &["commit", "-q", "-m", "lib"]);
        sh(&app, &["push", "-q", "origin", "HEAD:main"]);
        let one = home.agent("task-1");
        let slot = home.take(None, &one).await.dir;
        // As etd's git is allowed to by the owner's settings.
        sh(&slot, &["-c", "protocol.file.allow=always", "submodule", "--quiet", "update", "--init"]);
        home.ends(&one);

        // Nothing of its own in it: the next agent has the slot.
        let two = home.agent("task-2");
        assert_eq!(home.take(None, &two).await.dir, slot);
        sh(&slot.join("lib"), &["commit", "-q", "--allow-empty", "-m", "only here"]);
        home.ends(&two);
        let three = home.agent("task-3");
        assert_eq!(home.take(None, &three).await.dir, home.at("app-slot-2"));
        assert!(run(&slot.join("lib"), &["log", "-1", "--format=%s"]).unwrap() == "only here" && home.wip().is_empty());
    }

    /// A repository inside the slot is in no commit of it: the slot is left alone.
    #[tokio::test]
    async fn a_slot_with_work_that_cannot_be_kept_is_not_taken() {
        let mut home = Home::new();
        let one = home.agent("task-1");
        let slot = home.take(None, &one).await.dir;
        let inner = slot.join("inner");
        std::fs::create_dir(&inner).unwrap();
        sh(&inner, &["init", "-q"]);
        sh(&inner, &["commit", "-q", "--allow-empty", "-m", "inner"]);
        std::fs::write(inner.join("work"), "work\n").unwrap();
        home.ends(&one);
        let two = home.agent("task-2");
        assert_eq!(home.take(None, &two).await.dir, home.at("app-slot-2"));
        assert_eq!(std::fs::read_to_string(inner.join("work")).unwrap(), "work\n");
        assert!(home.wip().is_empty(), "not a new branch each time: {:?}", home.wip());
    }

    #[tokio::test]
    async fn a_slot_is_free_when_its_agent_says_so_or_ends() {
        let mut home = Home::new();
        let one = home.agent("one");
        let slot = home.take(None, &one).await.dir;
        assert_eq!(home.take(None, &one).await.dir, slot, "asked twice: the same");
        let two = home.agent("two");
        assert!(free(&slot, &two).unwrap_err().to_string().contains("one has "), "not another's");
        assert_eq!(free(&slot, &one).unwrap(), slot);
        assert_eq!(home.take(None, &two).await.dir, slot);
        assert!(free(&home.at("app"), &two).is_err(), "the owner's own checkout is no slot");
        // Another process with the same pid is not the agent.
        let other = Holder { started: "earlier".into(), ..two.clone() };
        assert!(two.alive() && !other.alive());
        home.ends(&two);
        assert!(!two.alive());
    }

    #[tokio::test]
    async fn a_closed_tasks_branch_leaves_its_slot() {
        let mut home = Home::new();
        let one = home.agent("task-1");
        let slot = home.take(Some("task-1"), &one).await.dir;
        assert!(leave(&slot, "task-1").unwrap_err().to_string().contains("at work"));
        home.ends(&one);
        std::fs::write(slot.join("a"), "changed\n").unwrap();
        assert!(leave(&slot, "task-1").unwrap_err().to_string().contains("not committed"));
        assert_eq!(home.head(&slot), "task-1");
        sh(&slot, &["checkout", "-q", "a"]);
        leave(&slot, "task-1").unwrap();
        assert_eq!(home.head(&slot), "HEAD");
        sh(&home.at("app"), &["branch", "-D", "task-1"]);
        // Another task has the slot by now: that one stays on its branch.
        let two = home.agent("task-2");
        assert_eq!(home.take(Some("task-2"), &two).await.dir, slot);
        leave(&slot, "task-1").unwrap();
        assert_eq!(home.head(&slot), "task-2");
    }

    #[tokio::test]
    async fn slots_that_nobody_uses_go() {
        let mut home = Home::new();
        let (one, two) = (home.agent("task-1"), home.agent("task-2"));
        let first = home.take(Some("task-1"), &one).await.dir;
        let second = home.take(None, &two).await.dir;
        std::fs::write(second.join("a"), "changed\n").unwrap();
        home.ends(&two);
        let now = config::now_secs();
        let root = home.at("");
        assert_eq!(clean_in(&root, IDLE, now + DAY).unwrap(), 0, "used a day ago");
        assert_eq!(clean_in(&root, IDLE, now + 4 * DAY).unwrap(), 1);
        assert!(first.exists(), "its agent still runs");
        assert!(!second.exists() && home.wip().len() == 1, "{:?}", home.wip());
        assert!(home.at("app").join("a").exists());
    }

    #[test]
    fn over_counts_all_in_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("in")).unwrap();
        std::fs::write(dir.path().join("in/file"), vec![1; 200_000]).unwrap();
        assert!(over(dir.path(), 100_000) && !over(dir.path(), 10_000_000));
    }

    #[test]
    fn the_claude_above_a_command() {
        let table = "    1     0 systemd\n   10     1 claude\n   20    10 /bin/zsh\n   30    20 etd\n   40     1 /opt/my apps/node\n   50    40 -zsh\n   60    50 etd\n   70     1 bash\n   80    70 etd\n";
        assert_eq!(claude_in(table, 30), Some(10));
        assert_eq!(claude_in(table, 60), Some(40), "claude from npm");
        assert_eq!(claude_in(table, 80), None, "only shells");
        assert_eq!(claude_in(table, 99), None);
        assert!(claude_in("  5 4 .claude-wrapped\n 4 1 mm\n 6 5 bash\n 7 6 etd", 7) == Some(5), "Nix's wrapper");
    }
}
