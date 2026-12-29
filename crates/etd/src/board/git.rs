//! The Board's git: Accept's merge, the removal of a closed task's branch, and
//! which repository a folder is in. Where agents work: `slots`.
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use et_proto::board::{Board, Change, Cleanup, Reply, Status, Task};

use super::dispatch::runs_script;
use super::exec::{exec_on, is_off};
use super::gate::{act, as_owner, as_owner_if, make_if, Here};
use super::store::Store;
use crate::config;
use crate::group::{run_with_group_timeout, GRACE};

/// Accept's merge on another machine: a fetch, a push and a fetch again.
const MERGE_TIMEOUT: Duration = Duration::from_secs(90);

/// Origin's main branch is its default one (`origin/HEAD`, which `git clone`
/// sets), else the first of these that it has.
pub(crate) const TRUNKS: [&str; 2] = ["main", "master"];

/// In a script, after a fetch: `$main` is origin's main branch (`TRUNKS`).
pub(super) const TRUNK: &str = "main=$(git symbolic-ref -q --short refs/remotes/origin/HEAD); main=${main#origin/}\n\
     [ -n \"$main\" ] && git rev-parse -q --verify \"refs/remotes/origin/$main\" >/dev/null || \
     { main=main; git rev-parse -q --verify refs/remotes/origin/main >/dev/null || main=master; }";

/// The start of a script in a checkout: git asks nobody for a password, and
/// `g` is git for what goes to origin, with git's own login first, else gh's
/// (a machine can have `gh auth login` and no git login).
fn shell_git() -> String {
    format!(
        "export GIT_TERMINAL_PROMPT=0\n\
         g() {{ if command -v gh >/dev/null 2>&1; then git -c '{}' \"$@\"; else git \"$@\"; fi; }}",
        crate::repos::GH_LOGIN
    )
}

/// Exit code of the merge script when the branch and main change the same lines.
const CONFLICT: i32 = 3;

/// Exit code of the merge script when origin's main does not have the branch.
const NOT_PUSHED: i32 = 4;

/// Exit code of the merge script when the branch is not at the commit the
/// owner looked at (et-ios PLAN-review §3.2); it prints the branch's tip.
const MOVED: i32 = 5;

/// The merge script's words once origin's main has the branch: then the tip (its full hash),
/// and `already` when it was there before.
const MERGED: &str = "etd: in origin's main:";

/// The merge script's words when `~/<project>` did not move to origin's main.
const STALE: &str = "etd: checkout not updated";

/// The merge script's words before the commit that wrote DONE into the task's
/// plan rows, and when origin did not take that commit.
const ROWS: &str = "etd: plan rows:";
const NO_ROWS: &str = "etd: plan rows not written";

/// Merges `branch` into main on origin, not in a checkout, then reads origin
/// again: the script says `MERGED` only when origin's main has the branch's
/// tip. A branch that has all of main goes as it is; one behind main gets a
/// merge commit, made without a worktree (`git merge-tree`).
/// If main moved between the fetch and the push, once more from the new main.
/// A task from a plan row (`refs`) gets DONE in that row, in a commit of its
/// own on top that goes with the same push (`etd plan-done`, Board #293); an
/// etd there that does not know the command writes none.
/// Nothing changes until origin has the branch; then the remote's copy goes,
/// and `~/<project>` moves up to origin's main if it can. The worktree and
/// the local branch go once the task is done (`clean`), not here: the owner
/// may revise it during the merge (Board #267). `looked`: the commit the
/// owner looked at; the branch at another one exits `MOVED` before any change.
fn merge_script(id: u32, project: &str, branch: &str, refs: &[String], looked: &str) -> String {
    let git = shell_git();
    let refs: Vec<String> = refs.iter().filter(|r| r.contains('#')).map(|r| crate::ops::sh_word(r)).collect();
    let rows = match refs.as_slice() {
        [] => "rows=".to_string(),
        refs => format!(
            "rows=$(\"$ETD_EXE\" plan-done $new {id} {} 2>/dev/null)\n\
             case \"$rows\" in *[!0-9a-f]*) rows=;; esac",
            refs.join(" ")
        ),
    };
    let looked = match looked {
        "" => String::new(),
        looked => format!("[ \"$tip\" = \"$(git rev-parse -q --verify '{looked}^{{commit}}')\" ] || {{ echo \"$tip\"; exit {MOVED}; }}\n"),
    };
    format!(
        "cd -- ~/{project} || exit 1\n\
         {git}\n\
         tip=$(git rev-parse -q --verify 'refs/heads/{branch}^{{commit}}') || {{ echo 'there is no branch {branch} in ~/{project}'; exit 1; }}\n\
         {looked}\
         base= pushed=\n\
         while :; do\n\
         why=$(g fetch -q origin 2>&1) || {{ echo \"git fetch origin said: $why\"; exit {NOT_PUSHED}; }}\n\
         {TRUNK}\n\
         before=$base\n\
         base=$(git rev-parse -q --verify refs/remotes/origin/$main) || {{ echo 'origin has no main'; exit 1; }}\n\
         [ -z \"$pushed\" ] || [ \"$base\" != \"$before\" ] || {{ echo \"git push said: $pushed\"; exit {NOT_PUSHED}; }}\n\
         already=\n\
         if git merge-base --is-ancestor $tip $base; then already=already; new=$base\n\
         elif git merge-base --is-ancestor $base $tip; then new=$tip\n\
         else\n\
         tree=$(git merge-tree --write-tree $base $tip 2>/dev/null); rc=$?\n\
         [ $rc -eq 1 ] && exit {CONFLICT}\n\
         [ $rc -eq 0 ] || {{ echo 'git merge-tree failed (it needs git 2.38 or later)'; exit 1; }}\n\
         new=$(git commit-tree $tree -p $base -p $tip -m 'Merge branch {branch} (Board #{id})' 2>&1) || {{ echo \"git commit-tree said: $new\"; exit 1; }}\n\
         fi\n\
         {rows}\n\
         [ -z \"$rows\" ] || new=$rows\n\
         [ \"$new\" != \"$base\" ] || break\n\
         why=$(g push -q origin $new:refs/heads/$main 2>&1) && break\n\
         [ -z \"$already\" ] || {{ echo '{NO_ROWS}'; rows=; break; }}\n\
         [ -z \"$pushed\" ] || {{ echo \"git push said: $why\"; exit {NOT_PUSHED}; }}\n\
         pushed=$why; [ -n \"$pushed\" ] || pushed='no reason given'\n\
         done\n\
         if [ -z \"$already\" ]; then\n\
         why=$(g fetch -q origin 2>&1) || {{ echo \"the push ended, but then git fetch origin said: $why\"; exit {NOT_PUSHED}; }}\n\
         git merge-base --is-ancestor $tip refs/remotes/origin/$main || {{ echo \"the push ended, but origin's $main does not have $tip\"; exit {NOT_PUSHED}; }}\n\
         fi\n\
         echo \"{MERGED} $tip $already\"\n\
         [ -z \"$rows\" ] || echo \"{ROWS} $(git rev-parse --short $rows)\"\n\
         g push -q origin --delete {branch} >/dev/null 2>&1\n\
         if [ \"$(git symbolic-ref -q --short HEAD)\" = $main ]; then git merge --ff-only -q refs/remotes/origin/$main >/dev/null 2>&1 || echo '{STALE}'; fi\n\
         exit 0"
    )
}

/// What follows `MERGED`: the tip, and `already`.
fn merged_words(output: &str) -> impl Iterator<Item = &str> {
    output.split_once(MERGED).and_then(|(_, rest)| rest.lines().next()).unwrap_or_default().split_whitespace()
}

/// The note of an accepted task, from what the merge script printed.
fn merged_note(machine: &str, project: &str, branch: &str, output: &str) -> String {
    let mut words = merged_words(output);
    let tip: String = words.next().unwrap_or("?").chars().take(7).collect();
    let mut note = match words.next() {
        Some("already") => format!("accepted; origin's main had {branch} ({tip}) already"),
        _ => format!("accepted; {branch} ({tip}) is in origin's main: {machine} read it back from origin after the push"),
    };
    if let Some((_, commit)) = output.split_once(ROWS) {
        note += &format!(". Its plan row says DONE ({})", commit.split_whitespace().next().unwrap_or("?"));
    } else if output.contains(NO_ROWS) {
        note += ". Its plan row does not say DONE: origin did not take that commit";
    }
    if output.contains(STALE) {
        note += &format!(". ~/{project} on {machine} stays where it was (it has its own commits or changes): pull it there");
    }
    note
}

/// Accept of a task's branch (PLAN-autopilot D6): `merge_script` on
/// `machine`. Done only when origin's main has the branch. On a conflict the
/// task goes back to its agent to rebase; on any other failure it stays in
/// review with git's reason, and nothing changed. The script takes a while:
/// its result is only for the review that the owner accepted, of the delivery
/// at `at` (Board #267). A branch that is not at `tip`, the commit the owner
/// looked at, is not merged, and the Board does not change.
pub(super) async fn merge(
    here: &Here<'_>,
    store: &Store,
    id: u32,
    (machine, project, branch): (&str, &str, &str),
    at: u64,
    tip: &str,
) -> Reply {
    if !et_proto::board::session_ok(project) || !et_proto::board::session_ok(branch) || et_proto::board::tip_ok(tip).is_err() {
        return Reply::Error { error: format!("#{id}: {project} / {branch}: not a safe repository or branch name") };
    }
    let Some(merging) = store.merging(id) else {
        return Reply::Error { error: format!("#{id} is accepted already: {branch} is being merged now") };
    };
    let accepted =
        |board: &Board| board.tasks.iter().any(|t| t.id == id && matches!(&t.status, Status::Review { at: since, .. } if *since == at));
    let moved_on = |what: String| Reply::Error { error: format!("#{id} changed after you accepted it, so it is not done: {what}") };
    let refs = {
        let board = store.board.lock().await;
        // An Accept that came just before the first one's merge ended.
        if !accepted(&board) {
            return moved_on(format!("{branch} was not merged"));
        }
        board.tasks.iter().find(|t| t.id == id).map(|t| t.refs.clone()).unwrap_or_default()
    };
    let why = match exec_on(here, store, machine, &merge_script(id, project, branch, &refs, tip), MERGE_TIMEOUT).await {
        Ok((Some(0), output)) => {
            let note = merged_note(machine, project, branch, &output);
            let tip = merged_words(&output).next().unwrap_or_default().to_string();
            let done =
                |board: &mut Board| board.accept_merged(et_proto::confirm::owner(), here.own, id, (note.clone(), tip), config::now_secs());
            if let Some(out) = make_if(store, id, done, accepted).await {
                return out.reply;
            }
            // Its agent reads there that main has the first part.
            let text = format!("{note}. The task changed during the merge, so it is not done.");
            as_owner(here, store, id, Change::Note { text }).await;
            return moved_on(format!("{branch}, as it was then, is in origin's main"));
        }
        Ok((Some(MOVED), output)) => {
            let now = output.split_whitespace().last().unwrap_or("?");
            return Reply::Error { error: moved(id, branch, now, tip) };
        }
        Ok((Some(CONFLICT), _)) => {
            let text = format!(
                "Accepted, but {branch} and main change the same lines: rebase {branch} on main, fix the conflicts, run the checks again, push {branch}, and deliver again."
            );
            let revise = Change::Revise { text, tip: tip.to_string() };
            let Some(out) = as_owner_if(here, store, id, revise, accepted).await else {
                return moved_on(format!("{branch} was not merged: it and main change the same lines"));
            };
            drop(merging);
            return match out.action {
                Some(action) => act(here, store, action, out.reply).await,
                None => out.reply,
            };
        }
        Ok((code, output)) => {
            let code = code.map_or("a signal".to_string(), |c| format!("exit {c}"));
            let output: String = output.trim().chars().take(1000).collect();
            format!("{code}: {}", if output.is_empty() { "no reason given" } else { &output })
        }
        Err(e) => format!("{e:#}"),
    };
    let text = format!(
        "Accept: etd does not see {branch} in origin's main. Fix it on {machine}, then Accept again (it sees what origin has). {why}"
    );
    if as_owner_if(here, store, id, Change::Note { text }, accepted).await.is_none() {
        return moved_on(format!("etd does not see {branch} in origin's main ({why})"));
    }
    Reply::Error { error: format!("#{id} stays in review: etd does not see {branch} in origin's main ({why})") }
}

/// The answer to an Accept of `looked` when `branch` is at `now` (et-ios
/// PLAN-review §3.2).
fn moved(id: u32, branch: &str, now: &str, looked: &str) -> String {
    let short = |hash: &str| hash.chars().take(7).collect::<String>();
    format!(
        "#{id} stays in review: {branch} moved after you looked (it is at {} now, you looked at {}): look again",
        short(now),
        short(looked)
    )
}

/// The cleanup script's words before the reason why the branch stays.
const KEPT: &str = "etd: kept:";

/// The cleanup script's words before the branch's tip once all is removed.
const REMOVED: &str = "etd: removed:";

/// Removes the branch `task-<id>` of a closed task (Board #98), only when
/// nothing is lost: its session ended, no changes (ignored files such as
/// `target/` do not count), and origin's main has all its commits. A slot that
/// is still on the branch stays, and leaves it (`etd slot leave`); a worktree
/// `~/<project>-task-<id>` of an older etd goes. Else it says why and changes
/// nothing. No worktree and no branch: no words. The branch follows origin's
/// main before `git branch -d`: git compares with that then, not with this
/// checkout's HEAD.
fn cleanup_script(id: u32, project: &str) -> String {
    let git = shell_git();
    format!(
        "kept() {{ echo \"{KEPT} $*\"; exit 0; }}\n\
         cd -- ~/{project} 2>/dev/null || exit 0\n\
         {git}\n\
         tree=~/{project}-task-{id}\n\
         tip=$(git rev-parse -q --verify 'refs/heads/task-{id}^{{commit}}')\n\
         slot=$(git for-each-ref --format='%(worktreepath)' refs/heads/task-{id})\n\
         case \"$slot\" in *-slot-[0-9]*) tree=$slot;; *) slot=;; esac\n\
         [ -e \"$tree\" ] || [ -n \"$tip\" ] || exit 0\n\
         i=0\n\
         while {}; do\n\
         i=$((i + 1)); [ $i -ge 10 ] && kept 'its session task-{id} still runs (etd looks again when that ends)'\n\
         sleep 0.5\n\
         done\n\
         why=$(g fetch -q origin 2>&1) || kept \"git fetch origin said: $why\"\n\
         {TRUNK}\n\
         git rev-parse -q --verify refs/remotes/origin/$main >/dev/null || kept 'origin has no main'\n\
         head=\n\
         if [ -e \"$tree\" ]; then\n\
         head=$(git -C \"$tree\" rev-parse -q --verify HEAD) || kept 'it is not a git worktree'\n\
         changes=$(git -C \"$tree\" status --porcelain --untracked-files=normal 2>&1) || kept \"git status said: $changes\"\n\
         [ -z \"$changes\" ] || kept \"it has changes that are not committed: $(echo \"$changes\" | head -n 5 | tr '\\n' ';')\"\n\
         fi\n\
         for commit in $tip $head; do\n\
         git merge-base --is-ancestor $commit refs/remotes/origin/$main || kept \"origin's $main does not have its commit $(git rev-parse --short $commit)\"\n\
         done\n\
         {} && kept 'its session task-{id} runs again'\n\
         if [ -n \"$slot\" ]; then why=$(etd slot leave \"$slot\" task-{id} 2>&1) || kept \"$why\"\n\
         elif [ -e \"$tree\" ]; then why=$(git worktree remove --force \"$tree\" 2>&1) || kept \"git worktree remove said: $why\"\n\
         else git worktree prune; fi\n\
         if [ -n \"$tip\" ]; then\n\
         git branch -q --set-upstream-to=origin/$main task-{id} >/dev/null 2>&1\n\
         why=$(git branch -d -- task-{id} 2>&1) || kept \"git branch -d said: $why\"\n\
         fi\n\
         echo \"{REMOVED} $(git rev-parse --short ${{tip:-$head}})\"",
        runs_script(&format!("task-{id}")),
        runs_script(&format!("task-{id}"))
    )
}

/// The task's note after `cleanup_script`, and whether the branch is gone.
/// Nothing there: no note.
fn cleanup_note(cleanup: &Cleanup, ran: anyhow::Result<(Option<i32>, String)>) -> (Option<String>, bool) {
    let Cleanup { id, machine, project } = cleanup;
    let place = format!("branch task-{id} of ~/{project} on {machine}");
    let why = match ran {
        Ok((Some(0), output)) => match (output.split_once(KEPT), output.split_once(REMOVED)) {
            (Some((_, why)), _) => why.to_string(),
            (_, Some((_, tip))) => {
                return (Some(format!("{place} removed: origin's main has it ({})", tip.trim())), true);
            }
            _ => return (None, true),
        },
        Ok((code, output)) => format!("{}: {output}", code.map_or("a signal".to_string(), |c| format!("exit {c}"))),
        // The same words each time: the task has them once.
        Err(e) if is_off(&e) => format!("{machine} is off or asleep; etd looks again when it is back"),
        Err(e) => format!("{e:#}"),
    };
    let why: String = why.trim().chars().take(1000).collect();
    (Some(format!("{place} stays: {why}")), false)
}

/// Removes a closed task's branch if nothing is lost; the note says what
/// happened. If the machine is off, it waits until that is back.
pub(super) async fn clean(here: &Here<'_>, store: &Store, cleanup: &Cleanup) {
    let Cleanup { id, machine, project } = cleanup;
    // Reopened and started meanwhile, its agent waits for this.
    let _tree = store.tree(*id).await;
    let closed = |board: &Board| board.tasks.iter().any(|t| t.id == *id && t.status.closed());
    if !closed(&*store.board.lock().await) {
        return; // reopened meanwhile
    }
    let ran = exec_on(here, store, machine, &cleanup_script(*id, project), MERGE_TIMEOUT).await;
    let off = ran.as_ref().is_err_and(is_off);
    let (note, gone) = cleanup_note(cleanup, ran);
    let mut first = true;
    if gone || off {
        let told = |t: &Task| t.id == *id && t.notes.iter().any(|n| Some(&n.text) == note.as_ref());
        let change = |board: &mut Board| {
            if gone {
                board.cleaned(cleanup);
            } else {
                board.cleanup_waits(cleanup);
                first = !board.tasks.iter().any(told);
            }
            true
        };
        store.mutate_quietly(change).await;
    }
    if let Some(text) = note.filter(|_| first) {
        tracing::info!("#{id}: {text}");
        as_owner(here, store, *id, Change::Note { text }).await;
    }
}

/// The name of the git repository folder that holds `dir`, or empty. In a
/// git worktree (`~/etd-task-27`, PLAN-autopilot D6) the main checkout's.
pub(crate) fn project_of(dir: &Path) -> String {
    let Some(root) = checkout_of(dir) else { return String::new() };
    let name = |d: &Path| d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // A worktree's `.git` is a file: `gitdir: <main>/.git/worktrees/<name>`.
    let main = std::fs::read_to_string(root.join(".git")).ok().and_then(|text| {
        let gitdir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
        let worktrees = gitdir.parent()?;
        let dot_git = worktrees.parent()?;
        (worktrees.file_name()? == "worktrees" && dot_git.file_name()? == ".git").then(|| dot_git.parent().map(name))?
    });
    main.unwrap_or_else(|| name(root))
}

/// The git checkout (or worktree) that holds `dir`.
pub(crate) fn checkout_of(dir: &Path) -> Option<&Path> {
    dir.ancestors().find(|d| d.join(".git").exists())
}

/// What `git <args>` prints in `repo`. None: git says no.
pub(super) fn git(repo: &Path, args: &[&str]) -> anyhow::Result<Option<String>> {
    let out = std::process::Command::new("git").arg("-C").arg(repo).args(args).output()?;
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

/// `repo` has the ref `name`.
pub(super) fn has(repo: &Path, name: &str) -> anyhow::Result<bool> {
    Ok(git(repo, &["rev-parse", "--verify", "--quiet", name])?.is_some())
}

/// `branch` of origin, as a checkout last saw it.
pub(super) fn on_origin(branch: &str) -> String {
    format!("refs/remotes/origin/{branch}")
}

/// The branch of origin where the work in `checkout` lands: the checkout's
/// own if origin has it, else origin's main branch. None: no origin.
pub(crate) fn lands_on(checkout: &Path) -> Option<String> {
    let own = git(checkout, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok().flatten();
    let mut candidates = own.into_iter().chain(trunks(checkout));
    candidates.find(|b| has(checkout, &on_origin(b)).unwrap_or(false))
}

/// The names origin's main branch can have in `repo`, the likeliest first:
/// its default branch (`origin/HEAD`), then `TRUNKS`.
pub(crate) fn trunks(repo: &Path) -> Vec<String> {
    let head = git(repo, &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"]).ok().flatten();
    let head = head.as_deref().and_then(|h| h.strip_prefix("origin/")).map(String::from);
    let mut names: Vec<String> = head.into_iter().collect();
    for trunk in TRUNKS {
        if !names.iter().any(|n| n == trunk) {
            names.push(trunk.into());
        }
    }
    names
}

/// How long `update` may take (a slow network, a remote that does not answer).
const UPDATE_TIMEOUT: Duration = Duration::from_secs(60);

/// Best effort: `git pull --ff-only` in the checkout `repo`, with no
/// prompt for a password or a host key. It never changes local work: git
/// refuses a pull that is not a fast-forward or that touches changed files.
/// Returns a line that says what it did.
pub(super) async fn update(repo: &Path) -> String {
    match remote_git(repo, &["pull", "--ff-only", "--quiet"]).await {
        Ok(()) => format!("{}: up to date with its remote", repo.display()),
        Err(why) => format!("{}: not updated ({why})", repo.display()),
    }
}

/// `git <args>` in `repo`, which asks its remote; else why it failed.
pub(super) async fn remote_git(repo: &Path, args: &[&str]) -> Result<(), String> {
    remote_git_in(repo, args, UPDATE_TIMEOUT).await
}

/// `remote_git` that may take `limit`. Past it git gets SIGTERM, and removes
/// its lock files; the ssh it started ends with it. A command of a terminal
/// runs this in `group::unless_ended`.
pub(super) async fn remote_git_in(repo: &Path, args: &[&str], limit: Duration) -> Result<(), String> {
    remote_git_as("git", repo, args, limit).await
}

/// `remote_git_in` with the git `program`.
async fn remote_git_as(program: impl AsRef<OsStr>, repo: &Path, args: &[&str], limit: Duration) -> Result<(), String> {
    let mut git = tokio::process::Command::new(program);
    git.arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match run_with_group_timeout(&mut git, limit, GRACE).await {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let why = String::from_utf8_lossy(&out.stderr);
            Err(why.lines().last().map_or(format!("git {} failed", args[0]), |line| line.trim().to_string()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Err(format!("git {} took more than {} s", args[0], limit.as_secs())),
        Err(e) => Err(format!("git: {e}")),
    }
}

/// The worktree `<repo>-<branch>` next to `repo`, which an etd before the
/// slots (Board #333) made for the task of `branch`: its agent goes on there.
pub(super) fn own_worktree(repo: &Path, branch: &str) -> Option<PathBuf> {
    let name = repo.file_name()?.to_string_lossy();
    Some(repo.with_file_name(format!("{name}-{branch}"))).filter(|dir| dir.join(".git").exists())
}

#[cfg(test)]
mod tests {
    use et_proto::board::{Ask, Caller, Op};
    use et_proto::Response;

    use super::super::dispatch::{came_back, round};
    use super::super::gate::gate;
    use super::super::testing::{git, Hub};
    use super::{cleanup_script, merge_script, *};
    use crate::config;
    use crate::group::testing::{ends, pid_in, STARTED};

    /// Board #267: Accept's merge takes a while. What the owner does to the
    /// task meanwhile holds, and a second tap merges nothing twice.
    #[tokio::test]
    async fn merge_does_not_close_task_revised_mid_merge() {
        let hub = Hub::new().await;
        hub.repository();
        hub.delivered("hub").await;
        hub.hold_git("push");
        let meanwhile = async {
            hub.held("push").await;
            let Reply::Error { error } = hub.change(1, Change::Accept { tip: String::new() }).await else { panic!("merged twice") };
            assert!(error.contains("is being merged now"), "{error}");
            // Its agent reads it at its next stop: it is working, says its last report.
            hub.store.board.lock().await.agents.get_mut("hub/task-1").unwrap().state = "working".into();
            let Reply::Changed { task } = hub.change(1, Change::Revise { text: "and the docs".into(), tip: String::new() }).await else {
                panic!()
            };
            assert_eq!(task.status.word(), "doing");
            hub.go("push");
        };
        let (accepted, ()) = tokio::join!(hub.change(1, Change::Accept { tip: String::new() }), meanwhile);
        let Reply::Error { error } = accepted else { panic!("{accepted:?}") };
        assert!(error.contains("changed after you accepted it"), "{error}");
        let task = hub.task().await;
        assert_eq!(task.status.word(), "doing", "{:?}", task.notes);
        assert!(task.notes.last().unwrap().text.contains("is in origin's main"), "its agent reads that: {:?}", task.notes);
        assert!(hub.at("etd-task-1").exists(), "its agent works there");

        // Delivered again: this Accept is for that.
        let worker = Caller::Agent { session: "task-1".into(), claude_session: "abc-1".into(), project: "etd".into(), cwd: String::new() };
        let deliver = Op::Change { id: 1, change: Change::Deliver { note: "docs".into(), tip: String::new(), delivery: None } };
        gate(&hub.here(), Ask { by: worker, op: deliver }, "hub", false).await;
        assert!(
            matches!(hub.change(1, Change::Accept { tip: String::new() }).await, Reply::Changed { task } if task.status.word() == "done")
        );
        // Then the dispatcher removes the worktree and the branch.
        let round = round(&hub.store, config::now_secs()).await.unwrap();
        clean(&hub.here(), &hub.store, &round.cleanups[0]).await;
        assert!(!hub.at("etd-task-1").exists(), "{:?}", hub.task().await.notes);
        assert!(hub.task().await.trees.is_empty());
    }

    /// et-ios PLAN-review §3.2: Accept of the commit the owner looked at. The
    /// branch moved since: nothing is merged, the Board does not change, and
    /// the answer says where it is now.
    #[tokio::test]
    async fn accept_refuses_a_branch_that_moved_after_the_owner_looked() {
        let hub = Hub::new().await;
        hub.repository();
        hub.delivered("hub").await;
        let head = |dir: &str, name: &str| {
            let out = std::process::Command::new("git").arg("-C").arg(hub.at(dir)).args(["rev-parse", name]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let (looked, main) = (head("etd", "task-1"), head("origin", "main"));
        git(&hub.at("etd-task-1"), &["commit", "-q", "--allow-empty", "-m", "three"]);
        let now = head("etd", "task-1");
        let before = hub.task().await;

        let reply = hub.change(1, Change::Accept { tip: looked.clone() }).await;
        let error = format!(
            "#1 stays in review: task-1 moved after you looked (it is at {} now, you looked at {}): look again",
            &now[..7],
            &looked[..7]
        );
        assert_eq!(reply, Reply::Error { error });
        assert_eq!(hub.task().await, before, "the Board does not change");
        assert_eq!(head("origin", "main"), main, "nothing is merged");
        // A short hash of the commit it is at, and the next Accept merges.
        assert!(
            matches!(hub.change(1, Change::Accept { tip: now[..10].into() }).await, Reply::Changed { task } if task.status.word() == "done")
        );
        assert_eq!(head("origin", "main"), now);
    }

    /// Board #267: reopened and started while its worktree is removed, the
    /// task's agent starts after that, and not in a folder that goes away.
    #[tokio::test]
    async fn a_start_waits_for_the_removal_of_its_worktree() {
        let hub = Hub::new().await;
        hub.repository();
        hub.delivered("hub").await;
        git(&hub.at("etd-task-1"), &["push", "-q", "origin", "HEAD:main"]);
        hub.change(1, Change::Done { note: String::new(), delivery: None }).await;
        let round = round(&hub.store, config::now_secs()).await.unwrap();
        hub.hold_git("fetch");
        let new = || std::fs::read_to_string(hub.at("mm.log")).unwrap_or_default().contains("new ");
        let meanwhile = async {
            hub.held("fetch").await;
            hub.change(1, Change::Reopen).await;
            let go = async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert!(!new(), "the worktree is not removed yet");
                hub.go("fetch");
            };
            tokio::join!(hub.ask(Op::Start { id: 1, on: "hub".into(), with: vec![] }), go);
            assert!(new() && !hub.at("etd-task-1").exists());
        };
        let here = hub.here();
        tokio::join!(clean(&here, &hub.store, &round.cleanups[0]), meanwhile);
    }

    /// Board #267: a worktree on a machine that is off is removed when that
    /// machine is back, and the task says once that it waits.
    #[tokio::test]
    async fn cleanup_retries_after_machine_was_off() {
        let hub = Hub::new().await;
        hub.delivered("laptop").await;
        hub.change(1, Change::Done { note: String::new(), delivery: None }).await;
        let mut now = config::now_secs();
        let notes = hub.task().await.notes.len();
        for _ in 0..2 {
            came_back(&hub.store, "laptop").await;
            let cleanups = round(&hub.store, now).await.unwrap().cleanups;
            assert_eq!(cleanups.len(), 1);
            clean(&hub.here(), &hub.store, &cleanups[0]).await;
            let task = hub.task().await;
            assert_eq!((task.notes.len(), task.trees[0].off), (notes + 1, true), "{:?}", task.notes);
            assert!(task.notes.last().unwrap().text.ends_with("stays: laptop is off or asleep; etd looks again when it is back"));
            assert_eq!(round(&hub.store, now + 1).await.unwrap().cleanups, [], "not before it is back");
            // Long enough after that: its next request is a reason to look again.
            now += 3600;
            hub.store.board.lock().await.tasks[0].trees[0].tried = Some(1);
        }
    }

    #[tokio::test]
    async fn update_fast_forwards_and_never_overwrites_local_work() {
        let dir = tempfile::tempdir().unwrap();
        let (origin, clone, other) = (dir.path().join("origin"), dir.path().join("clone"), dir.path().join("other"));
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "--bare"]);
        git(dir.path(), &["clone", "-q", origin.to_str().unwrap(), clone.to_str().unwrap()]);
        std::fs::write(clone.join("a.txt"), "a\n").unwrap();
        git(&clone, &["add", "."]);
        git(&clone, &["commit", "-q", "-m", "a"]);
        git(&clone, &["push", "-q", "origin", "HEAD:main"]);
        git(&clone, &["branch", "-q", "--set-upstream-to=origin/main"]);
        // Someone else pushes; the old checkout catches up.
        git(dir.path(), &["clone", "-q", origin.to_str().unwrap(), other.to_str().unwrap()]);
        std::fs::write(other.join("b.txt"), "b\n").unwrap();
        git(&other, &["add", "."]);
        git(&other, &["commit", "-q", "-m", "b"]);
        git(&other, &["push", "-q", "origin", "HEAD:main"]);
        let said = update(&clone).await;
        assert!(said.ends_with("up to date with its remote"), "{said}");
        assert!(clone.join("b.txt").exists());
        // A local change to a file the remote also changed: not touched.
        std::fs::write(other.join("a.txt"), "theirs\n").unwrap();
        git(&other, &["commit", "-q", "-am", "theirs"]);
        git(&other, &["push", "-q", "origin", "HEAD:main"]);
        std::fs::write(clone.join("a.txt"), "mine\n").unwrap();
        let said = update(&clone).await;
        assert!(said.contains("not updated"), "{said}");
        assert_eq!(std::fs::read_to_string(clone.join("a.txt")).unwrap(), "mine\n");
        // No remote at all: a line, no error.
        let lone = dir.path().join("lone");
        std::fs::create_dir_all(&lone).unwrap();
        git(&lone, &["init", "-q"]);
        assert!(update(&lone).await.contains("not updated"));
    }

    /// Its ssh waits for a remote that does not answer: it ends with git.
    #[tokio::test]
    async fn a_remote_that_does_not_answer_leaves_nothing_running() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        crate::testing::script(dir.path(), "git", &format!("sleep 60 & echo $! > {}; wait", pidfile.display()));
        let e = remote_git_as(dir.path().join("git"), dir.path(), &["pull"], STARTED).await.unwrap_err();
        assert!(e.contains("git pull took more than"), "{e}");
        let pid = pid_in(&pidfile).await;
        assert!(ends(pid).await, "sleep {pid} still runs");
    }

    /// Accept's script on real repositories: done only when origin's main
    /// has the branch, whatever the checkout on the agent's machine says.
    #[tokio::test]
    async fn accept_merges_on_origin_and_says_done_only_when_origin_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (origin, repo, other) = (home.join("origin"), home.join("etd"), home.join("other"));
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "--bare", "-b", "main"]);
        git(home, &["clone", "-q", origin.to_str().unwrap(), repo.to_str().unwrap()]);
        let commit_file = |dir: &Path, file: &str, text: &str| {
            std::fs::write(dir.join(file), text).unwrap();
            git(dir, &["add", file]);
            git(dir, &["commit", "-q", "-m", file]);
        };
        commit_file(&repo, "a.txt", "a\n");
        git(&repo, &["push", "-q", "origin", "HEAD:main"]);
        git(&repo, &["branch", "-q", "--set-upstream-to=origin/main"]);
        git(home, &["clone", "-q", origin.to_str().unwrap(), other.to_str().unwrap()]);
        let mut env: crate::tmux::Env = std::env::vars().collect();
        env.insert("HOME".into(), home.to_str().unwrap().into());
        for (name, value) in
            [("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@t"), ("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@t")]
        {
            env.insert(name.into(), value.into());
        }
        let work = |branch: &str, file: &str, text: &str| {
            let tree = home.join(format!("etd-{branch}"));
            git(&repo, &["worktree", "add", "-q", "-b", branch, tree.to_str().unwrap()]);
            commit_file(&tree, file, text);
            git(&tree, &["push", "-q", "origin", branch]);
        };
        // Another agent's work reaches origin's main first.
        let elsewhere = |file: &str, text: &str| {
            git(&other, &["pull", "-q", "--ff-only", "origin", "main"]);
            commit_file(&other, file, text);
            git(&other, &["push", "-q", "origin", "HEAD:main"]);
        };
        let accept = async |id: u32, branch: &str| match crate::ops::exec(&env, &merge_script(id, "etd", branch, &[], "")).await {
            Response::ExecResult { output, exit_code, .. } => (exit_code, String::from_utf8_lossy(&output).into_owned()),
            other => panic!("{other:?}"),
        };
        let commit = |dir: &Path, name: &str| {
            let out = std::process::Command::new("git").arg("-C").arg(dir).args(["rev-parse", "-q", "--verify", name]).output().unwrap();
            out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        let has = |dir: &Path, tip: &str| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["merge-base", "--is-ancestor", tip, "main"])
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        };

        // Main is where the branch started: it goes as it is.
        work("task-1", "b.txt", "b\n");
        let tip = commit(&repo, "task-1").unwrap();
        let (code, output) = accept(1, "task-1").await;
        assert_eq!(code, Some(0), "{output}");
        let note = merged_note("gmktec", "etd", "task-1", &output);
        assert_eq!(note, format!("accepted; task-1 ({}) is in origin's main: gmktec read it back from origin after the push", &tip[..7]));
        assert_eq!(commit(&origin, "main").as_deref(), Some(tip.as_str()));
        assert_eq!(commit(&origin, "task-1"), None, "the remote's branch is gone");
        assert!(home.join("etd-task-1").exists() && commit(&repo, "task-1").is_some(), "the worktree goes once it is done (`clean`)");
        assert_eq!(commit(&repo, "main"), commit(&origin, "main"), "the checkout moved up");

        // Main has moved on, other lines: a merge commit on origin.
        work("task-2", "c.txt", "c\n");
        elsewhere("d.txt", "d\n");
        let (tip, theirs) = (commit(&repo, "task-2").unwrap(), commit(&origin, "main").unwrap());
        let (code, output) = accept(2, "task-2").await;
        assert_eq!(code, Some(0), "{output}");
        assert!(has(&origin, &tip) && has(&origin, &theirs), "origin's main has both");
        assert_eq!(commit(&origin, "main^2").as_deref(), Some(tip.as_str()));
        assert_eq!(commit(&repo, "main"), commit(&origin, "main"));

        // Another push comes between the fetch and the push (Board #267):
        // once more, from the new main.
        work("task-6", "g.txt", "g\n");
        commit_file(&other, "h.txt", "h\n");
        let hook = repo.join(".git/hooks");
        std::fs::create_dir_all(&hook).unwrap();
        let first = home.join("first");
        let body = format!(
            "[ -e {0} ] && exit 0\ntouch {0}\nunset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX\n\
             git -C {1} pull -q --rebase origin main && git -C {1} push -q origin HEAD:main",
            first.display(),
            other.display()
        );
        crate::testing::script(&hook, "pre-push", &body);
        let tip = commit(&repo, "task-6").unwrap();
        let (code, output) = accept(6, "task-6").await;
        assert_eq!(code, Some(0), "{output}");
        assert!(first.exists() && has(&origin, &tip) && has(&origin, &commit(&other, "HEAD").unwrap()), "origin's main has both");
        std::fs::remove_file(hook.join("pre-push")).unwrap();

        // Main changed the same lines: back to the agent, nothing changed.
        work("task-3", "a.txt", "mine\n");
        elsewhere("a.txt", "theirs\n");
        let before = commit(&origin, "main");
        let (code, _) = accept(3, "task-3").await;
        assert_eq!(code, Some(CONFLICT));
        assert_eq!(commit(&origin, "main"), before);
        assert!(home.join("etd-task-3").exists() && commit(&repo, "task-3").is_some(), "the work stays");

        // The push fails: not done, git's reason, the work stays.
        work("task-4", "e.txt", "e\n");
        git(&repo, &["remote", "set-url", "--push", "origin", home.join("nowhere").to_str().unwrap()]);
        let before = commit(&origin, "main");
        let (code, output) = accept(4, "task-4").await;
        assert_eq!(code, Some(NOT_PUSHED), "{output}");
        assert!(!output.contains(MERGED), "{output}");
        assert!(output.contains("does not appear to be a git repository"), "git's reason: {output}");
        assert_eq!(commit(&origin, "main"), before);
        assert!(commit(&origin, "task-4").is_some(), "the copy on origin stays");
        assert!(home.join("etd-task-4").exists() && commit(&repo, "task-4").is_some(), "the work stays");

        // Someone merged it by hand: a second Accept sees that and pushes nothing.
        git(&other, &["pull", "-q", "--no-rebase", "--no-edit", "origin", "task-4"]);
        git(&other, &["push", "-q", "origin", "HEAD:main"]);
        let (code, output) = accept(4, "task-4").await;
        assert_eq!(code, Some(0), "{output}");
        assert!(merged_note("gmktec", "etd", "task-4", &output).starts_with("accepted; origin's main had task-4"), "{output}");

        // From a plan row (Board #293): `etd plan-done` (here a stand-in, which
        // makes a commit as it does) writes DONE on top, in the same push.
        git(&repo, &["remote", "set-url", "--push", "origin", origin.to_str().unwrap()]);
        crate::testing::script(
            home,
            "plan-done",
            "[ \"$1 $4\" = \"plan-done it's.md#L5\" ] && git commit-tree \"$2^{tree}\" -p \"$2\" -m \"row $3\"",
        );
        let refs = ["docs/x.md".to_string(), "it's.md#L5".to_string()];
        let with_rows = async |id: u32, exe: &Path| {
            let script = merge_script(id, "etd", &format!("task-{id}"), &refs, "");
            match crate::ops::exec(&env, &format!("ETD_EXE={}\n{script}", exe.display())).await {
                Response::ExecResult { output, exit_code, .. } => (exit_code, String::from_utf8_lossy(&output).into_owned()),
                other => panic!("{other:?}"),
            }
        };
        work("task-7", "i.txt", "i\n");
        let tip = commit(&repo, "task-7").unwrap();
        let (code, output) = with_rows(7, &home.join("plan-done")).await;
        assert_eq!(code, Some(0), "{output}");
        let row = commit(&origin, "main").unwrap();
        assert_eq!(commit(&origin, "main^").as_deref(), Some(tip.as_str()), "{output}");
        let note = merged_note("gmktec", "etd", "task-7", &output);
        assert!(note.ends_with(&format!(". Its plan row says DONE ({})", &row[..7])), "{note}");
        assert_eq!(commit(&repo, "main"), commit(&origin, "main"));
        // The branch was in main already: only the row's commit goes. Then
        // an etd that does not know the command: merged, no row.
        let (code, output) = with_rows(7, &home.join("plan-done")).await;
        assert_eq!((code, commit(&origin, "main^")), (Some(0), Some(row)), "{output}");
        assert!(merged_note("gmktec", "etd", "task-7", &output).contains("had task-7"), "{output}");
        work("task-8", "j.txt", "j\n");
        let tip = commit(&repo, "task-8");
        let (code, output) = with_rows(8, Path::new("/nowhere/etd")).await;
        assert_eq!((code, commit(&origin, "main")), (Some(0), tip), "{output}");
        assert!(!merged_note("gmktec", "etd", "task-8", &output).contains("plan row"), "{output}");

        // A checkout with its own commit stays where it is, and the note says so.
        work("task-5", "f.txt", "f\n");
        commit_file(&repo, "local.txt", "local\n");
        let (code, output) = accept(5, "task-5").await;
        assert_eq!(code, Some(0), "{output}");
        assert!(merged_note("gmktec", "etd", "task-5", &output).ends_with("pull it there"), "{output}");
        assert!(!has(&origin, &commit(&repo, "main").unwrap()), "local.txt is not pushed");
    }

    /// The cleanup of a closed task on real repositories (Board #98): the
    /// branch, and a worktree of an older etd, go only when nothing is lost.
    #[tokio::test]
    async fn cleanup_removes_only_a_branch_that_origin_has() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (origin, repo, other, bin) = (home.join("origin"), home.join("etd"), home.join("other"), home.join("bin"));
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "--bare", "-b", "main"]);
        git(home, &["clone", "-q", origin.to_str().unwrap(), repo.to_str().unwrap()]);
        let commit_file = |dir: &Path, file: &str, text: &str| {
            std::fs::write(dir.join(file), text).unwrap();
            git(dir, &["add", file]);
            git(dir, &["commit", "-q", "-m", file]);
        };
        commit_file(&repo, ".gitignore", "target/\n");
        git(&repo, &["push", "-q", "origin", "HEAD:main"]);
        git(home, &["clone", "-q", origin.to_str().unwrap(), other.to_str().unwrap()]);
        // The node's sessions: what `sessions` lists.
        std::fs::create_dir_all(&bin).unwrap();
        let sessions = home.join("sessions");
        std::fs::write(&sessions, "TARGET TITLE\n").unwrap();
        crate::testing::script(&bin, "mm", &format!("cat {}", sessions.display()));
        let mut env: crate::tmux::Env = std::env::vars().collect();
        env.insert("HOME".into(), home.to_str().unwrap().into());
        env.insert("PATH".into(), format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
        // Work on task-<id>, with a build in it.
        let work = |id: u32| {
            let tree = home.join(format!("etd-task-{id}"));
            git(&repo, &["worktree", "add", "-q", "-b", &format!("task-{id}"), tree.to_str().unwrap()]);
            commit_file(&tree, &format!("{id}.txt"), "x\n");
            std::fs::create_dir_all(tree.join("target")).unwrap();
            std::fs::write(tree.join("target/etd"), "build").unwrap();
            git(&tree, &["push", "-q", "-u", "origin", &format!("task-{id}")]);
        };
        // Merged elsewhere: `~/etd` here stays behind.
        let merge = |id: u32| {
            git(&other, &["pull", "-q", "--no-rebase", "--no-edit", "origin", "main", &format!("task-{id}")]);
            git(&other, &["push", "-q", "origin", "HEAD:main"]);
        };
        let clean = async |id: u32| {
            let ran = match crate::ops::exec(&env, &cleanup_script(id, "etd")).await {
                Response::ExecResult { output, exit_code, .. } => (exit_code, String::from_utf8_lossy(&output).into_owned()),
                other => panic!("{other:?}"),
            };
            assert_eq!(ran.0, Some(0), "{}", ran.1);
            cleanup_note(&Cleanup { id, machine: "gmktec".into(), project: "etd".into() }, Ok(ran))
        };
        let there = |id: u32| {
            let branch = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["rev-parse", "-q", "--verify", &format!("refs/heads/task-{id}")])
                .output()
                .unwrap()
                .status
                .success();
            (home.join(format!("etd-task-{id}")).exists(), branch)
        };
        let stays = |(note, gone): (Option<String>, bool), id: u32, why: &str| {
            let note = note.unwrap();
            assert!(!gone && note.starts_with(&format!("branch task-{id} of ~/etd on gmktec stays: ")), "{note}");
            assert!(note.contains(why), "{note}");
            assert_eq!(there(id), (true, true), "the work stays");
        };

        // Merged, only ignored files besides: both go, though ~/etd is behind.
        work(1);
        merge(1);
        let (note, gone) = clean(1).await;
        let note = note.unwrap();
        assert!(gone && note.starts_with("branch task-1 of ~/etd on gmktec removed: origin's main has it ("), "{note}");
        assert_eq!(there(1), (false, false));
        assert_eq!(clean(1).await, (None, true), "nothing there: no note");

        // Not in origin's main, though pushed as a branch.
        work(2);
        stays(clean(2).await, 2, "origin's main does not have its commit");

        // Merged, but a new file, then a changed one.
        merge(2);
        let tree = home.join("etd-task-2");
        std::fs::write(tree.join("new.txt"), "new\n").unwrap();
        stays(clean(2).await, 2, "not committed: ?? new.txt");
        std::fs::remove_file(tree.join("new.txt")).unwrap();
        std::fs::write(tree.join("2.txt"), "changed\n").unwrap();
        stays(clean(2).await, 2, "2.txt");
        git(&tree, &["checkout", "-q", "2.txt"]);

        // Its own commit on no branch.
        git(&tree, &["checkout", "-q", "--detach"]);
        commit_file(&tree, "loose.txt", "loose\n");
        stays(clean(2).await, 2, "origin's main does not have its commit");
        git(&tree, &["checkout", "-q", "task-2"]);

        // Its session runs; task-20 is another one.
        std::fs::write(&sessions, "TARGET TITLE\ntask-2 x\n").unwrap();
        stays(clean(2).await, 2, "its session task-2 still runs");
        std::fs::write(&sessions, "TARGET TITLE\ntask-20 x\n").unwrap();

        // origin does not answer: what it has is not known.
        git(&repo, &["remote", "set-url", "origin", home.join("nowhere").to_str().unwrap()]);
        stays(clean(2).await, 2, "git fetch origin said");
        git(&repo, &["remote", "set-url", "origin", origin.to_str().unwrap()]);

        assert!(clean(2).await.1);
        assert_eq!(there(2), (false, false));

        // In a slot: that stays with its build, on no branch.
        crate::testing::script(&bin, "etd", "[ \"$1 $2 $4\" = 'slot leave task-4' ] && git -C \"$3\" switch -q --detach");
        let slot = home.join("etd-slot-1");
        git(&repo, &["worktree", "add", "-q", "-b", "task-4", slot.to_str().unwrap()]);
        commit_file(&slot, "4.txt", "x\n");
        git(&slot, &["push", "-q", "origin", "task-4"]);
        let note = clean(4).await.0.unwrap();
        assert!(note.contains("origin's main does not have its commit") && there(4).1, "{note}");
        merge(4);
        std::fs::write(slot.join("4.txt"), "changed\n").unwrap();
        let note = clean(4).await.0.unwrap();
        assert!(note.contains("4.txt") && there(4).1, "{note}");
        git(&slot, &["checkout", "-q", "4.txt"]);
        let (note, gone) = clean(4).await;
        assert!(gone && !there(4).1 && slot.join("4.txt").exists(), "{note:?}");

        // The machine does not answer.
        let cleanup = Cleanup { id: 3, machine: "gmktec".into(), project: "etd".into() };
        let (note, gone) = cleanup_note(&cleanup, Err(anyhow::anyhow!("gmktec did not answer in 90 s")));
        assert_eq!((note.as_deref(), gone), (Some("branch task-3 of ~/etd on gmktec stays: gmktec did not answer in 90 s"), false));
    }

    /// Origin's default branch is neither main nor master: Accept merges into
    /// it (`origin/HEAD`), not into an old main that origin has too.
    #[tokio::test]
    async fn accept_merges_into_origins_default_branch() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (origin, seed, repo) = (home.join("origin"), home.join("seed"), home.join("etd"));
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "--bare", "-b", "trunk"]);
        git(home, &["clone", "-q", origin.to_str().unwrap(), seed.to_str().unwrap()]);
        let commit_file = |dir: &Path, file: &str| {
            std::fs::write(dir.join(file), file).unwrap();
            git(dir, &["add", file]);
            git(dir, &["commit", "-q", "-m", file]);
        };
        commit_file(&seed, "a.txt");
        git(&seed, &["push", "-q", "origin", "HEAD:trunk", "HEAD:main"]);
        commit_file(&seed, "b.txt");
        git(&seed, &["push", "-q", "origin", "HEAD:trunk"]);
        git(home, &["clone", "-q", origin.to_str().unwrap(), repo.to_str().unwrap()]);
        assert_eq!(trunks(&repo), ["trunk", "main", "master"]);
        git(&repo, &["checkout", "-q", "--detach"]);
        assert_eq!(lands_on(&repo).as_deref(), Some("trunk"), "not the old main");
        git(&repo, &["checkout", "-q", "trunk"]);

        let tree = home.join("etd-task-1");
        git(&repo, &["worktree", "add", "-q", "-b", "task-1", tree.to_str().unwrap()]);
        commit_file(&tree, "c.txt");
        git(&tree, &["push", "-q", "origin", "task-1"]);
        let mut env: crate::tmux::Env = std::env::vars().collect();
        env.insert("HOME".into(), home.to_str().unwrap().into());
        let Response::ExecResult { output, exit_code, .. } = crate::ops::exec(&env, &merge_script(1, "etd", "task-1", &[], "")).await
        else {
            panic!("not an exec result")
        };
        let output = String::from_utf8_lossy(&output);
        assert_eq!(exit_code, Some(0), "{output}");
        let commit = |name: &str| {
            let out =
                std::process::Command::new("git").arg("-C").arg(&origin).args(["rev-parse", "-q", "--verify", name]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let tip = std::process::Command::new("git").arg("-C").arg(&tree).args(["rev-parse", "HEAD"]).output().unwrap();
        assert_eq!(commit("trunk"), String::from_utf8_lossy(&tip.stdout).trim(), "{output}");
        assert_eq!(commit("main"), commit("trunk~2"), "the old main stays as it was");
    }
}
