//! Keeps the checkouts of one repository on several machines level
//! (et-proto `repos.rs`, `etd repos`): fetches often, and moves a checkout
//! forward to origin's commit when nothing in it can be lost.
//!
//! Every 5 minutes, and after a sleep, each machine looks at the repositories
//! in its home folder that another machine has too (the Board's machine says
//! which). Every 10 seconds it looks whether a ref in one moved: a push here
//! goes to the Board's machine at once, which asks the others to fetch. So a
//! push on one machine is on the others some 10 seconds later.
//!
//! A checkout moves only when it is on a branch that origin has, has no
//! commits and no changed files of its own, and no agent is at work in it
//! (the Board's machine knows them from their hooks). Then `git merge
//! --ff-only`, and its submodules. Never a merge, a rebase, a stash or a
//! push. `git config etd.sync false` in a checkout (or with `--global`)
//! leaves it alone.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context};
use et_proto::board::{Caller, Op, Reply};
use et_proto::repos::{origin_id, Checkout, CheckoutView, RepoView, State, AWAY};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::config::Paths;
use crate::group::run_with_group_timeout;
use crate::tmux::Env;
use crate::{board, wake};

const LOOK_EVERY: Duration = Duration::from_secs(10);
const FETCH_EVERY: Duration = Duration::from_secs(5 * 60);
/// After a round that got no answer from the Board's machine.
const RETRY: Duration = Duration::from_secs(60);
/// A look at a checkout, and a question to origin.
const LOOK_LIMIT: Duration = Duration::from_secs(20);
const FETCH_LIMIT: Duration = Duration::from_secs(60);
/// A move writes the files: it must reach its end.
const MOVE_LIMIT: Duration = Duration::from_secs(10 * 60);
/// Checkouts at the same time.
const AT_ONCE: usize = 4;
/// macOS asks the user before a program looks into one of these.
const GUARDED: [&str; 7] = ["Desktop", "Documents", "Downloads", "Library", "Movies", "Music", "Pictures"];

/// The git repositories in `home`, by name: `~/<name>` with a `.git` folder.
/// A worktree has a file there: it is an agent's, and stays as it is. A hidden
/// folder (~/.nvm, ~/.oh-my-zsh) is a tool's: its maker's next push must not
/// run in every shell here some seconds later.
pub(crate) fn folders(home: &Path) -> BTreeMap<String, PathBuf> {
    let Ok(entries) = std::fs::read_dir(home) else { return BTreeMap::new() };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .filter(|(name, _)| !name.starts_with('.') && !(cfg!(target_os = "macos") && GUARDED.contains(&name.as_str())))
        .filter(|(_, dir)| dir.join(".git").is_dir())
        .collect()
}

/// The git checkouts in `home` down to `depth` folders (`~/work/app` is 2),
/// nearest first. As in `folders`: no worktree, nothing in a hidden or guarded
/// folder; and nothing inside a checkout. Looks into 10 000 folders at most.
pub(crate) fn checkouts(home: &Path, depth: usize) -> Vec<PathBuf> {
    let (mut out, mut level, mut looked) = (Vec::new(), vec![home.to_path_buf()], 0);
    for down in 0..depth {
        let mut next = Vec::new();
        for dir in level {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            let mut found: Vec<PathBuf> = entries
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    !name.starts_with('.') && !(down == 0 && cfg!(target_os = "macos") && GUARDED.contains(&name.as_str()))
                })
                .map(|e| e.path())
                .collect();
            found.sort();
            for path in found {
                looked += 1;
                if looked > 10_000 {
                    return out;
                }
                match std::fs::symlink_metadata(path.join(".git")) {
                    Ok(git) if git.is_dir() => out.push(path),
                    // A worktree's, or a submodule's.
                    Ok(_) => {}
                    Err(_) => next.push(path),
                }
            }
        }
        level = next;
    }
    out
}

/// Says once that the Board offers no fix for `~/<name>`, and etd starts no
/// agent there and merges nothing (`session_ok`: such a name goes into scripts).
fn unsafe_name(name: &str) {
    static SAID: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());
    if !et_proto::board::session_ok(name) && SAID.lock().is_ok_and(|mut said| said.insert(name.to_string())) {
        warn!("repos: ~/{name}: not a name etd can use (letters, digits, '-', '_', '.'); no agent starts or fixes it there");
    }
}

/// git's own login first, else gh's (a machine can have only `gh auth login`):
/// for `git -c`.
pub(crate) const GH_LOGIN: &str = "credential.https://github.com.helper=!gh auth git-credential";

/// git in the repository of `dir`, whatever repository a git hook that etd was
/// started from names. It asks nobody for a password and runs no hook of the
/// repository. How it reaches origin (`GIT_SSH_COMMAND`, `core.sshCommand`) is
/// the user's.
pub(crate) fn git_command(env: &Env, dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear().envs(env).arg("-C").arg(dir).args(["-c", "core.hooksPath=/dev/null", "-c", "maintenance.auto=false"]);
    if crate::abilities::find("gh", env).is_some() {
        cmd.args(["-c", GH_LOGIN]);
    }
    // Set in a git hook: they would name another repository than `dir`.
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_PREFIX",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_SHALLOW_FILE",
        "GIT_NAMESPACE",
    ] {
        cmd.env_remove(name);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "false")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Runs git in `dir`: what it printed, or git's reason.
async fn git(env: &Env, dir: &Path, args: &[&str], limit: Duration) -> Result<String, String> {
    let mut cmd = git_command(env, dir);
    cmd.args(args).env("GIT_REFLOG_ACTION", "etd repos sync");
    // Past its time, git and all it started (ssh, a credential helper) get
    // SIGTERM first: git removes its lock files.
    let out = match run_with_group_timeout(&mut cmd, limit, Duration::from_secs(5)).await {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => return Err(format!("git {} took more than {} s", args[0], limit.as_secs())),
        Err(e) => return Err(format!("git: {e}")),
    };
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string());
    }
    let reason = reason(&String::from_utf8_lossy(&out.stderr));
    Err(if reason.is_empty() { format!("git {} failed", args[0]) } else { reason })
}

/// The one line of what git printed that says why it failed.
fn reason(said: &str) -> String {
    let lines: Vec<&str> = said.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let at = lines.iter().position(|l| l.starts_with("error:") || l.starts_with("fatal:")).unwrap_or(0);
    let line = |n: usize| lines.get(n).copied().unwrap_or_default();
    let mut reason = line(at).trim_start_matches("error:").trim_start_matches("fatal:").trim().to_string();
    if reason.ends_with(':') {
        // "… files would be overwritten by merge:", and the files below it.
        reason += &format!(" {}", line(at + 1));
    } else if at > 0 && reason.starts_with("Could not read from remote repository") {
        // ssh, or the server, said why just before.
        reason = line(at - 1).trim_start_matches("ERROR:").trim().to_string();
    }
    reason.chars().take(200).collect()
}

/// The origin of the checkout `dir`. None: it has none that another machine
/// could have, or its owner switched this off.
async fn origin(env: &Env, dir: &Path) -> Option<String> {
    let config = git(env, dir, &["config", "--get-regexp", r"^(remote\.origin\.url|etd\.sync)$"], LOOK_LIMIT).await.ok()?;
    let mut address = None;
    for line in config.lines() {
        match line.split_once(' ') {
            Some(("remote.origin.url", url)) if address.is_none() => address = origin_id(url),
            Some(("etd.sync", on)) if matches!(on.to_lowercase().as_str(), "false" | "no" | "off" | "0") => return None,
            _ => {}
        }
    }
    address
}

/// When git last wrote what `look` reads of the refs of `dir`: its branch, its
/// commits, and origin's branch.
type Stamp = [Option<SystemTime>; 5];

fn stamp(dir: &Path) -> Stamp {
    let git = dir.join(".git");
    let head = std::fs::read_to_string(git.join("HEAD")).unwrap_or_default();
    let theirs = format!("refs/remotes/origin/{}", head.trim().trim_start_matches("ref: refs/heads/"));
    ["HEAD", "logs/HEAD", "packed-refs", "reftable/tables.list", &theirs]
        .map(|file| std::fs::metadata(git.join(file)).and_then(|m| m.modified()).ok())
}

/// A checkout here, as `look` found it.
#[derive(Debug, Clone)]
struct Local {
    checkout: Checkout,
    /// A submodule stands on an older commit than the one the repository
    /// names. That is no change of anybody's: a pull without `git submodule
    /// update` leaves it so. One on a newer or on another commit is a change
    /// (Board #82: an agent's new version of a submodule was undone).
    old_submodule: bool,
    /// From before the look.
    stamp: Stamp,
    /// By how many commits this round moved it forward.
    moved: u32,
    /// Who is at work in it: this round left it where it is.
    agents: Vec<String>,
}

/// A submodule in a line of `git status --porcelain=v2` that only stands on
/// another commit than the one the repository names: its path, and that commit.
fn other_commit(line: &str) -> Option<(&str, &str)> {
    let fields: Vec<&str> = line.splitn(9, ' ').collect();
    let ["1", ".M", sub, _, _, _, _, pin, path] = fields.as_slice() else { return None };
    sub.starts_with("SC.").then_some((path, pin))
}

/// Origin's default branch, as `dir` last saw it; empty: not known.
async fn trunk(env: &Env, dir: &Path) -> String {
    // Set by `git clone`; not by `git remote add`.
    if let Ok(head) = git(env, dir, &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"], LOOK_LIMIT).await {
        return head.trim_start_matches("origin/").to_string();
    }
    for name in board::TRUNKS {
        if git(env, dir, &["rev-parse", "--quiet", "--verify", &format!("refs/remotes/origin/{name}")], LOOK_LIMIT).await.is_ok() {
            return name.into();
        }
    }
    String::new()
}

/// How `dir` stands to its origin, as it last saw it.
async fn look(env: &Env, name: &str, dir: &Path) -> Local {
    let mut c = Checkout { name: name.into(), ..Checkout::default() };
    let mut found = Local { checkout: c.clone(), old_submodule: false, stamp: stamp(dir), moved: 0, agents: vec![] };
    let args = ["status", "--porcelain=v2", "--branch", "--untracked-files=no", "--ignore-submodules=untracked"];
    let status = match git(env, dir, &args, LOOK_LIMIT).await {
        Ok(status) => status,
        Err(why) => {
            (found.checkout.blind, found.checkout.why) = (true, why);
            return found;
        }
    };
    for line in status.lines() {
        if let Some(branch) = line.strip_prefix("# branch.head ") {
            c.branch = if branch == "(detached)" { String::new() } else { branch.into() };
        } else if !line.starts_with('#') {
            let old = match other_commit(line) {
                Some((path, pin)) => git(env, &dir.join(path), &["merge-base", "--is-ancestor", "HEAD", pin], LOOK_LIMIT).await.is_ok(),
                None => false,
            };
            found.old_submodule |= old;
            c.changed += u32::from(!old);
        }
    }
    if !c.branch.is_empty() {
        let theirs = format!("refs/remotes/origin/{}", c.branch);
        c.tip = git(env, dir, &["rev-parse", "--quiet", "--verify", &theirs], LOOK_LIMIT).await.unwrap_or_default();
        if !c.tip.is_empty() {
            match git(env, dir, &["rev-list", "--left-right", "--count", &format!("HEAD...{}", c.tip)], LOOK_LIMIT).await {
                Ok(counts) => {
                    let mut counts = counts.split_whitespace().map(|n| n.parse().unwrap_or(0));
                    (c.ahead, c.behind) = (counts.next().unwrap_or(0), counts.next().unwrap_or(0));
                }
                // A branch without a first commit.
                Err(why) => (c.tip, c.why) = (String::new(), why),
            }
        }
    }
    if c.tip.is_empty() {
        c.trunk = trunk(env, dir).await;
    }
    found.checkout = c;
    found
}

/// Asks origin for its branches, and for the submodule commits they name. A
/// branch that origin deleted goes here too: else a checkout on it looks level.
async fn fetch(env: &Env, dir: &Path) -> Result<String, String> {
    git(env, dir, &["fetch", "--quiet", "--prune", "--no-write-fetch-head", "--no-auto-maintenance", "origin"], FETCH_LIMIT).await
}

/// `look`, with `ask` after a fetch. A checkout that cannot ask origin is blind.
async fn see(env: &Env, name: &str, dir: &Path, ask: bool) -> Local {
    let fetched = if ask { fetch(env, dir).await } else { Ok(String::new()) };
    let mut found = look(env, name, dir).await;
    let c = &mut found.checkout;
    if let (Err(why), false) = (fetched, c.branch.is_empty()) {
        c.blind = true;
        if c.why.is_empty() {
            c.why = why;
        }
    }
    found
}

/// `first`, and then what failed too.
fn both(first: &str, then: String) -> String {
    if first.is_empty() {
        then
    } else {
        format!("{first}; {then}")
    }
}

/// Moves `dir` forward to origin's commit, and its submodules to the commits
/// it then names, if nothing in it can be lost (`Checkout::may_move`). `found`
/// is the look at it. How it stands after.
async fn forward(env: &Env, dir: &Path, found: Local) -> Local {
    let before = &found.checkout;
    if !before.may_move() && !(matches!(before.state(), State::Level | State::Blind) && found.old_submodule) {
        return found;
    }
    let mut why = before.why.clone();
    if before.behind > 0 {
        // git too refuses when it would overwrite a file, also an ignored one.
        let merge = ["merge", "--ff-only", "--no-autostash", "--no-overwrite-ignore", "--quiet", &before.tip];
        if let Err(e) = git(env, dir, &merge, MOVE_LIMIT).await {
            return Local { checkout: Checkout { why: both(&why, e), ..before.clone() }, ..found };
        }
        info!("repos: {} moved forward {} commit(s) to {}", before.name, before.behind, &before.tip[..before.tip.len().min(7)]);
    }
    // Only those that were set up here (no `--init`).
    if dir.join(".gitmodules").exists() {
        if let Err(e) = git(env, dir, &["submodule", "--quiet", "update"], MOVE_LIMIT).await {
            why = both(&why, format!("submodules: {e}"));
        }
    }
    let mut after = look(env, &before.name, dir).await;
    after.moved = before.behind;
    after.checkout.blind |= before.blind;
    if after.checkout.why.is_empty() {
        after.checkout.why = why;
    }
    after
}

/// One round over the checkouts in `home` that another machine has too: those
/// in `only`, or all. With `ask`, fetches first. Tells the Board's machine how
/// they stand, and moves forward what it may: `me`, an agent's session here,
/// asks for its own folder too. How they stand after, by name.
async fn round(
    paths: &Paths,
    env: &Env,
    home: &Path,
    only: Option<&[String]>,
    ask: bool,
    me: Option<&str>,
) -> anyhow::Result<BTreeMap<String, Local>> {
    let _lock = Lock::take(paths).await?;
    // As the agents' hooks write their folders: without symlinks.
    let home = &home.canonicalize()?;
    let mut names = BTreeMap::new();
    for (name, dir) in folders(home) {
        unsafe_name(&name);
        if let Some(origin) = origin(env, &dir).await {
            names.insert(name, origin);
        }
    }
    let (shared, _) = tell(paths, Op::ReposHere { home: home.display().to_string(), names: names.clone() }).await?;
    names.retain(|name, origin| shared.contains(origin) && only.is_none_or(|only| only.contains(name)));

    let (mut set, turns) = (JoinSet::new(), Arc::new(Semaphore::new(AT_ONCE)));
    for name in names.into_keys() {
        let (env, dir, turns) = (env.clone(), home.join(&name), turns.clone());
        set.spawn(async move {
            let _turn = turns.acquire().await;
            let found = see(&env, &name, &dir, ask).await;
            (name, found)
        });
    }
    let mut found: BTreeMap<String, Local> = set.join_all().await.into_iter().collect();
    if found.is_empty() {
        return Ok(found);
    }

    // After the fetch: an agent that started meanwhile counts too.
    let (_, mut busy) = tell(paths, Op::ReposSeen { checkouts: found.values().map(|f| f.checkout.clone()).collect() }).await?;
    let mut news = vec![];
    for (name, one) in &mut found {
        one.agents = busy.remove(name).unwrap_or_default();
        one.agents.retain(|agent| agent.split_once('/').map(|(_, session)| session) != me);
        if !one.agents.is_empty() {
            continue;
        }
        let after = forward(env, &home.join(name), one.clone()).await;
        if after.checkout != one.checkout {
            news.push(after.checkout.clone());
        }
        *one = after;
    }
    if !news.is_empty() {
        tell(paths, Op::ReposSeen { checkouts: news }).await?;
    }
    Ok(found)
}

/// A report to the Board's machine. Its answer: the origins that another
/// machine has too, and the agents at work in the checkouts here, by name.
async fn tell(paths: &Paths, op: Op) -> anyhow::Result<(Vec<String>, BTreeMap<String, Vec<String>>)> {
    match board::ask_as(paths, Caller::You { project: String::new() }, op).await? {
        Reply::ReposSeen { shared, busy } => Ok((shared, busy)),
        other => bail!("unexpected answer {other:?}"),
    }
}

/// One round at a time on a machine: the daemon's, or an `etd repos sync`.
struct Lock {
    _file: std::fs::File,
}

impl Lock {
    async fn take(paths: &Paths) -> anyhow::Result<Lock> {
        std::fs::create_dir_all(&paths.state)?;
        let path = paths.state.join("repos.lock");
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
        let end = Instant::now() + FETCH_LIMIT * 2;
        // flock: released on close.
        while let Err(e) = file.try_lock() {
            if let std::fs::TryLockError::Error(e) = e {
                return Err(e).with_context(|| format!("lock {}", path.display()));
            }
            if Instant::now() > end {
                bail!("another `etd repos sync` runs here for {} s already", (FETCH_LIMIT * 2).as_secs());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(Lock { _file: file })
    }
}

/// Until the daemon ends: a round with a fetch every `fetch_every` and after
/// a sleep; in between, one for the checkouts whose refs moved (a commit, a
/// push, another branch, a new clone).
pub async fn run(paths: Paths, env: Env, home: PathBuf, look_every: Duration, fetch_every: Duration) {
    // All of them, also those that no other machine has: one can have it now.
    let mut known: BTreeMap<String, Stamp> = BTreeMap::new();
    let mut next = Instant::now();
    let mut asleep = wake::Look::default();
    loop {
        tokio::time::sleep(look_every).await;
        let stamps: BTreeMap<String, Stamp> = folders(&home).into_iter().map(|(name, dir)| (name, stamp(&dir))).collect();
        let ask = asleep.slept(wake::asleep()) || Instant::now() >= next;
        let moved: Vec<String> = stamps.iter().filter(|(name, now)| known.get(*name) != Some(now)).map(|(name, _)| name.clone()).collect();
        known = stamps;
        if !ask && moved.is_empty() {
            continue;
        }
        match round(&paths, &env, &home, (!ask).then_some(moved.as_slice()), ask, None).await {
            Ok(found) => {
                if ask {
                    next = Instant::now() + fetch_every;
                }
                // The fetch may have moved a ref after the stamp.
                known.extend(found.into_iter().map(|(name, one)| (name, one.stamp)));
            }
            // No Board, or an etd there that does not know this yet.
            Err(e) => {
                debug!("repos: {e:#}");
                next = Instant::now() + RETRY.min(fetch_every);
            }
        }
    }
}

/// The daemon's `run`.
pub async fn daemon(state: Arc<crate::server::State>) {
    let Some(home) = dirs::home_dir() else { return };
    run(state.paths().clone(), state.env().clone(), home, LOOK_EVERY, FETCH_EVERY).await
}

/// For an agent that starts in `cwd`: how the checkout there differs from
/// origin, or None when it is level (or is no checkout of its own).
pub async fn not_level(cwd: &str) -> Option<String> {
    let dir = board::checkout_of(Path::new(cwd)).filter(|d| d.join(".git").is_dir())?;
    let env: Env = std::env::vars().collect();
    origin(&env, dir).await?;
    let c = look(&env, &dir.file_name()?.to_string_lossy(), dir).await.checkout;
    (c.state() != State::Level && !c.blind).then(|| c.text())
}

pub const USAGE: &str = "\
  etd repos [--json]           the repositories that two or more machines have, and how far each
                               checkout is from origin
  etd repos sync [name]…       fetch now, and move the clean checkouts here forward (each etd does
                               this every 5 min, and seconds after a push on another machine);
                               `git config etd.sync false` in a checkout leaves it alone
  etd repos fix <name> <machine>
                               (you) an agent on <machine> brings its checkout level: it commits,
                               rebases and pushes what is there, and loses nothing";

/// `etd repos …`.
pub async fn cli(paths: &Paths, args: &[&str]) -> anyhow::Result<()> {
    match args {
        ["sync", names @ ..] => {
            let home = dirs::home_dir().context("no home directory")?;
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            let only = (!names.is_empty()).then_some(names.as_slice());
            let me = match board::caller() {
                Caller::Agent { session, .. } => Some(session),
                Caller::You { .. } => None,
            };
            let found = round(paths, &std::env::vars().collect(), &home, only, true, me.as_deref()).await?;
            for (name, one) in &found {
                let mut line = format!("{name}: {}", one.checkout.text());
                if one.moved > 0 {
                    line += &format!(", moved forward by {}", one.moved);
                }
                if !one.checkout.why.is_empty() {
                    line += &format!(" ({})", one.checkout.why);
                }
                if one.checkout.state() == State::Behind && !one.agents.is_empty() {
                    line += &format!("; not moved: {} at work there", one.agents.join(", "));
                }
                println!("{line}");
            }
            for name in names.iter().filter(|name| !found.contains_key(*name)) {
                println!("{name}: no other machine has this repository in its home folder (or it is switched off: `git config etd.sync`)");
            }
            Ok(())
        }
        ["fix", name, machine] => {
            let op = Op::ReposFix { repo: name.to_string(), machine: machine.to_string() };
            match board::wait_for_app(paths, board::ask_as(paths, board::caller(), op).await?).await? {
                Reply::Started { id, machine, session, .. } => {
                    println!("#{id}: an agent works on it in {machine}/{session} (`etd task show {id}`)");
                    Ok(())
                }
                Reply::Changed { task } => {
                    println!("#{}: {machine} is off or asleep; an agent starts on it when {machine} is back", task.id);
                    Ok(())
                }
                other => bail!("unexpected answer {other:?}"),
            }
        }
        [] | ["--json"] => {
            let reply = board::ask_as(paths, board::caller(), Op::Repos).await?;
            let Reply::Repos { repos } = &reply else { bail!("unexpected answer {reply:?}") };
            if !args.is_empty() {
                println!("{}", serde_json::to_string_pretty(&reply)?);
                return Ok(());
            }
            print!("{}", table(repos));
            Ok(())
        }
        ["help"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => bail!("usage:\n{USAGE}"),
    }
}

/// `etd repos`: one line for a repository that is level everywhere, else one
/// for each machine.
pub(crate) fn table(repos: &[RepoView]) -> String {
    if repos.is_empty() {
        return "no repository is in the home folder of two or more machines\n".into();
    }
    let wide = repos.iter().map(|r| r.name.len()).max().unwrap_or(0);
    let old = |c: &CheckoutView| match crate::config::now_secs().saturating_sub(c.seen) {
        0..AWAY => String::new(),
        _ => format!(" (seen {})", board::ago(c.seen)),
    };
    let mut out = String::new();
    for repo in repos {
        let name = |first: bool| if first { repo.name.as_str() } else { "" };
        if repo.checkouts.iter().all(|c| c.state == State::Level) {
            let machines: Vec<String> = repo.checkouts.iter().map(|c| format!("{}{}", c.machine, old(c))).collect();
            out += &format!("{:wide$}  level: {}\n", repo.name, machines.join(", "));
            continue;
        }
        for (i, c) in repo.checkouts.iter().enumerate() {
            let folder = if c.name == repo.name { String::new() } else { format!(" (~/{})", c.name) };
            let mut line = format!("{:wide$}  {}{folder}: {}", name(i == 0), c.machine, c.text);
            if c.state != State::Level && c.branch != "main" && !c.branch.is_empty() && !c.text.contains(&c.branch) {
                line += &format!(" on {}", c.branch);
            }
            if !c.why.is_empty() {
                line += &format!(" ({})", c.why);
            }
            if let Some(long) = board::ago(c.since).strip_suffix(" ago").filter(|_| c.since > 0) {
                line += &format!(", for {long}");
            }
            line += &old(c);
            if !c.agents.is_empty() {
                line += &format!("; at work there: {}", c.agents.join(", "));
            }
            if let Some(id) = c.task {
                line += &format!("; #{id} brings it level");
            }
            out += &line;
            out.push('\n');
        }
    }
    if repos.iter().flat_map(|r| &r.checkouts).any(|c| c.fix) {
        out += "`etd repos fix <name> <machine>` starts an agent that brings one level.\n";
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A git that runs too long is stopped with all it started (ssh, a
    /// helper): one left behind holds `.git/*.lock` (Board #263).
    #[tokio::test]
    async fn a_git_that_runs_too_long_leaves_nothing_running() {
        let bin = tempfile::tempdir().unwrap();
        let pidfile = bin.path().join("pid");
        crate::testing::script(bin.path(), "git", &format!("sleep 60 & echo $! > {}; wait", pidfile.display()));
        let path = format!("{}:{}", bin.path().display(), std::env::var("PATH").unwrap());
        let env = Env::from([("PATH".to_string(), path)]);
        let e = git(&env, bin.path(), &["fetch"], Duration::from_millis(300)).await.unwrap_err();
        assert!(e.contains("took more than"), "{e}");
        let pid = crate::group::testing::pid_in(&pidfile).await;
        assert!(crate::group::testing::ends(pid).await, "sleep {pid} still runs");
    }

    /// A home folder with `app`, a clone of an origin next to it, whose
    /// address looks like one that another machine can have too.
    struct Setup {
        dir: tempfile::TempDir,
        env: Env,
    }

    impl Setup {
        fn new() -> Setup {
            let dir = tempfile::tempdir().unwrap();
            let config = format!(
                "[user]\n name = t\n email = t@t\n[init]\n defaultBranch = main\n[protocol \"file\"]\n allow = always\n[url \"{0}/\"]\n insteadOf = https://example.test/\n",
                dir.path().display()
            );
            std::fs::write(dir.path().join(".gitconfig"), config).unwrap();
            let mut env: Env = std::env::vars().filter(|(k, _)| !k.starts_with("GIT_")).collect();
            env.insert("HOME".into(), dir.path().display().to_string());
            env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
            let setup = Setup { dir, env };
            setup.sh(".", "git init -q --bare lib.git; git init -q --bare app.git; for r in lib app; do git clone -q https://example.test/$r.git other-$r 2>&1; done");
            setup.sh("other-lib", "echo 1 > l; git add l; git commit -qm l1; git push -q origin main");
            setup.sh("other-app", "echo 1 > a; git add a; git commit -qm a1; git push -q origin main");
            setup.sh(".", "git clone -q https://example.test/app.git");
            setup
        }

        fn sh(&self, dir: &str, script: &str) -> String {
            let mut cmd = std::process::Command::new("sh");
            let out = cmd.args(["-ec", script]).current_dir(self.dir.path().join(dir)).env_clear().envs(&self.env).output().unwrap();
            assert!(out.status.success(), "{script}: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        }

        /// A commit on origin, from another machine.
        fn push(&self, file: &str) {
            self.sh(
                "other-app",
                &format!("git fetch -q; git rebase -q origin/main; echo more >> {file}; git add {file}; git commit -qm {file}; git push -q origin main"),
            );
        }

        /// What a round does with `app`: how it stands after, and how far it moved.
        async fn sync(&self) -> (Checkout, u32) {
            let dir = self.dir.path().join("app");
            assert_eq!(origin(&self.env, &dir).await.unwrap(), "example.test/app");
            let after = forward(&self.env, &dir, see(&self.env, "app", &dir, true).await).await;
            (after.checkout, after.moved)
        }

        fn head(&self, dir: &str) -> String {
            self.sh(dir, "git rev-parse HEAD")
        }
    }

    #[tokio::test]
    async fn a_clean_checkout_moves_forward_and_no_work_is_touched() {
        let s = Setup::new();
        assert_eq!(s.sync().await.0.state(), State::Level);
        s.push("a");
        s.push("b");
        let (c, moved) = s.sync().await;
        assert_eq!((c.state(), moved), (State::Level, 2));
        assert_eq!(s.head("app"), s.head("other-app"));

        // A file that is not in git and that origin now has: git refuses, and says why.
        s.sh("app", "echo mine > c");
        s.push("c");
        let (c, _) = s.sync().await;
        assert!(c.state() == State::Behind && c.why.ends_with("untracked working tree files would be overwritten by merge: c"), "{c:?}");
        assert_eq!(s.sh("app", "cat c"), "mine");
        // An ignored one too: git alone would overwrite it without a word.
        s.sh("app", "echo c > .git/info/exclude");
        let (c, _) = s.sync().await;
        assert!(c.state() == State::Behind && !c.why.is_empty(), "{c:?}");
        assert_eq!(s.sh("app", "cat c"), "mine");
        s.sh("app", "rm c .git/info/exclude");
        assert_eq!(s.sync().await.1, 1);
        assert!(s.sh("app", "git reflog -1").contains("etd repos sync: Fast-forward"));

        // A changed file, also one that origin did not touch: it stays.
        s.push("a");
        s.sh("app", "echo mine > b");
        let (c, moved) = s.sync().await;
        assert_eq!((c.state(), c.text().as_str(), moved), (State::Changed, "1 commit behind, 1 file changed", 0));
        // A commit of its own: split; pushed after a rebase: level.
        s.sh("app", "git commit -qam mine");
        let (c, _) = s.sync().await;
        assert_eq!((c.state(), c.ahead, c.behind), (State::Split, 1, 1));
        s.sh("app", "git rebase -q origin/main && git push -q origin HEAD:main");
        assert_eq!(s.sync().await.0.state(), State::Level);
        s.sh("app", "git commit -q --allow-empty -m more");
        assert_eq!(s.sync().await.0.text(), "1 commit not pushed");
        s.sh("app", "git push -q origin main; git checkout -q -b side");
        assert_eq!(s.sync().await.0.text(), "branch side is not on origin");
        s.sh("app", "git checkout -q --detach");
        assert_eq!(s.sync().await.0.text(), "on no branch");
    }

    /// Merged and deleted on origin: the checkout stays on a branch that is
    /// nowhere else.
    #[tokio::test]
    async fn a_branch_that_was_deleted_on_origin_is_not_level() {
        let s = Setup::new();
        s.sh("app", "git checkout -q -b side; git commit -q --allow-empty -m side; git push -q origin side");
        assert_eq!(s.sync().await.0.state(), State::Level);
        s.sh("other-app", "git push -q origin :side");
        let c = s.sync().await.0;
        assert_eq!((c.state(), c.text().as_str(), c.trunk.as_str()), (State::OffOrigin, "branch side is not on origin", "main"));
        // No `git clone` said which is origin's default branch.
        s.sh("app", "git remote set-head origin -d");
        assert_eq!(s.sync().await.0.trunk, "main");
        // On one of origin's branches, nobody asks.
        s.sh("app", "git checkout -q main");
        assert_eq!(s.sync().await.0.trunk, "");
    }

    /// A login helper that cannot run would hide git's own reason.
    #[test]
    fn gh_gives_the_login_only_where_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let env = Env::from([("PATH".to_string(), dir.path().display().to_string())]);
        let asks_gh = || git_command(&env, dir.path()).as_std().get_args().any(|a| a.to_string_lossy().contains("gh auth"));
        std::fs::write(dir.path().join("gh"), "notes").unwrap();
        assert!(!asks_gh());
        crate::testing::script(dir.path(), "gh", "");
        assert!(asks_gh());
    }

    #[test]
    fn the_reason_is_the_line_that_says_why() {
        let ssh = "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.\n\nPlease make sure you have the correct access rights\nand the repository exists.\n";
        assert_eq!(reason(ssh), "git@github.com: Permission denied (publickey).");
        assert_eq!(reason("ERROR: Repository not found.\nfatal: Could not read from remote repository.\n"), "Repository not found.");
        let https = "fatal: could not read Username for 'https://github.com': terminal prompts disabled\n";
        assert_eq!(reason(https), "could not read Username for 'https://github.com': terminal prompts disabled");
        let merge = "error: The following untracked working tree files would be overwritten by merge:\n\tnotes.txt\nPlease move or remove them before you merge.\nAborting\n";
        assert_eq!(reason(merge), "The following untracked working tree files would be overwritten by merge: notes.txt");
        assert_eq!((reason("hint: x"), reason("")), ("hint: x".to_string(), String::new()));
    }

    #[tokio::test]
    async fn a_checkout_that_cannot_ask_origin_is_not_level() {
        let s = Setup::new();
        s.push("a");
        s.sh("app", "git fetch -q");
        s.push("a");
        s.sh(".", "mv app.git away.git");
        // It moves to what it knows, and says that this can be old.
        let (c, moved) = s.sync().await;
        assert_eq!((c.state(), c.text().as_str(), moved), (State::Blind, "cannot fetch from origin", 1));
        assert!(c.why.contains("does not appear to be a git repository"), "{c:?}");
        s.sh(".", "mv away.git app.git");
        let (c, moved) = s.sync().await;
        assert_eq!((c.state(), c.why.as_str(), moved), (State::Level, "", 1));

        s.sh("app", "echo broken > .git/index");
        let c = look(&s.env, "app", &s.dir.path().join("app")).await.checkout;
        assert_eq!((c.state(), c.text().as_str(), c.why.is_empty()), (State::Blind, "git cannot read it", false));
    }

    #[tokio::test]
    async fn a_submodule_follows_but_a_new_version_of_it_stays() {
        let s = Setup::new();
        s.sh("other-app", "git submodule -q add https://example.test/lib.git lib; git commit -qm lib; git push -q origin main");
        s.sync().await;
        s.sh("app", "git submodule -q update --init");
        let bump = || {
            s.sh("other-lib", "echo 2 >> l; git commit -qam l; git push -q origin main");
            s.sh("other-app/lib", "git fetch -q; git checkout -q origin/main");
            s.sh("other-app", "git commit -qam bump; git push -q origin main");
        };
        bump();
        assert_eq!((s.sync().await.0.state(), s.head("app/lib")), (State::Level, s.head("other-lib")));

        // A pull leaves the submodule behind: no change of anybody's.
        bump();
        s.sh("app", "git pull -q --ff-only");
        assert_ne!(s.head("app/lib"), s.head("other-lib"));
        let (c, _) = s.sync().await;
        assert_eq!((c.state(), s.head("app/lib")), (State::Level, s.head("other-lib")), "{c:?}");

        // An agent takes a new version of the submodule (Board #82): it stays.
        s.sh("other-lib", "echo 3 >> l; git commit -qam l; git push -q origin main");
        s.sh("app/lib", "git fetch -q; git checkout -q origin/main");
        s.push("a");
        let (c, moved) = s.sync().await;
        assert_eq!((c.state(), c.changed, moved, s.head("app/lib")), (State::Changed, 1, 0, s.head("other-lib")));
        s.sh("app", "git commit -qam bump; git rebase -q origin/main; git push -q origin HEAD:main");
        // Changes inside it stay too.
        s.push("a");
        s.sh("app/lib", "echo mine >> l");
        assert_eq!(s.sync().await.0.state(), State::Changed);
        assert!(s.sh("app/lib", "cat l").ends_with("mine"));
    }

    #[tokio::test]
    async fn why_it_cannot_ask_origin_stays_when_a_submodule_fails_too() {
        let s = Setup::new();
        s.sh("other-app", "git submodule -q add https://example.test/lib.git lib; git commit -qm lib; git push -q origin main");
        s.sync().await;
        s.sh("app", "git submodule -q update --init");
        s.sh("other-lib", "echo 2 >> l; git commit -qam l; git push -q origin main");
        s.sh("other-app/lib", "git fetch -q; git checkout -q origin/main");
        s.sh("other-app", "git commit -qam bump; git push -q origin main");
        s.sh("app", "git pull -q --ff-only; git config submodule.lib.update '!false'");
        s.sh(".", "mv app.git away.git");
        let c = s.sync().await.0;
        assert_eq!(c.state(), State::Blind);
        assert!(c.why.contains("does not appear to be a git repository") && c.why.contains("submodules: "), "{c:?}");
    }

    #[tokio::test]
    async fn a_checkout_can_be_left_out() {
        let s = Setup::new();
        let app = s.dir.path().join("app");
        assert!(folders(s.dir.path()).contains_key("app"));
        s.sh("app", "git config etd.sync off");
        assert_eq!(origin(&s.env, &app).await, None);
        s.sh("app", "git config etd.sync on");
        assert!(origin(&s.env, &app).await.is_some());
        s.sh("app", "git remote set-url origin /srv/git/app.git");
        assert_eq!(origin(&s.env, &app).await, None, "a folder of this machine only");
        s.sh("app", "git worktree add -q --detach ../app-topic");
        assert!(!folders(s.dir.path()).contains_key("app-topic"), "a worktree is an agent's");
        s.sh(".", "git clone -q app.git .app");
        assert!(!folders(s.dir.path()).contains_key(".app"), "a hidden folder is a tool's");
    }

    #[test]
    fn the_table_is_short_when_all_is_level() {
        let now = crate::config::now_secs();
        let c = |machine: &str, state, text: &str| CheckoutView {
            machine: machine.into(),
            name: "app".into(),
            branch: "main".into(),
            state,
            text: text.into(),
            why: String::new(),
            seen: now,
            since: if state == State::Level { 0 } else { now - 7300 },
            agents: vec![],
            task: None,
            fix: state != State::Level,
        };
        let repo = |checkouts| RepoView { name: "app".into(), origin: "example.test/app".into(), checkouts };
        let level = || c("mac", State::Level, "level with origin");
        assert_eq!(table(&[repo(vec![level(), c("nuc", State::Level, "")])]), "app  level: mac, nuc\n");
        let text = table(&[repo(vec![level(), c("nuc", State::Split, "split: 1 commit here, 2 on origin")])]);
        assert!(
            text.starts_with("app  mac: level with origin\n     nuc: split: 1 commit here, 2 on origin, for 2 h\n`etd repos fix"),
            "{text}"
        );
        let asleep = CheckoutView { seen: now - 86_400 * 3, ..level() };
        assert_eq!(table(&[repo(vec![asleep, c("nuc", State::Level, "")])]), "app  level: mac (seen 3 d ago), nuc\n");
    }
}
