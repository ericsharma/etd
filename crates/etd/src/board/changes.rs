//! Op `changes` (et-ios docs/PLAN-review.md §3.3): what a task's branch
//! changes, and the checks that `etd check` recorded on its commits (et-proto
//! `review`). A read-only script in `~/<project>` on the machine of the agent
//! that has the branch (its slots share that checkout's refs and notes), with
//! no fetch: what that checkout has now. With the branch gone, or for work on
//! main, the commits of the delivery instead. It also says how each check
//! stands on the tip and what else there is evidence for (Board #405,
//! et-proto `evidence`): that part is `etd check --evidence` there.
use std::time::Duration;

use et_proto::board::{session_ok, tip_ok, Reply};
use et_proto::evidence::{results, Found, Stages, Verified};
use et_proto::review::{ChangedFile, Changes, Check, CheckRun, Commit, MAX_COMMITS, MAX_DIFF, NOTES_REF};

use super::exec::{exec_on, is_off};
use super::gate::Here;
use super::git::TRUNK;
use super::store::Store;

/// The longest the script takes, on any machine.
pub(super) const CHANGES_TIMEOUT: Duration = Duration::from_secs(30);

/// Origin's main commits whose checks say what a project usually runs.
const USUAL_COMMITS: usize = 100;

/// The script's words: lines that start with these, then `FILES`, the files
/// (`git diff --numstat -z`), `DIFF` and the diff to the end.
const HEAD: &str = "etd-changes:";
const WHY: &str = "etd-why:";
const COMMIT: &str = "commit ";
const CHECK: &str = "check ";
const USUAL: &str = "usual ";
/// Origin's main there, then `merged` when it has the tip.
const MAIN: &str = "etd-main:";
/// `Found`, as JSON; an etd there that is older prints none.
const FOUND: &str = "etd-found: ";
/// The tip is in main, and nothing says where its work started.
const NO_BASE: &str = "etd-no-base";
const FILES: &str = "\netd-files\n";
const DIFF: &str = "\netd-diff\n";

/// The changes of `branch` in `~/<project>` from `since` (empty: from where it
/// left origin's main), and the notes of its trees. Changes nothing. `commit`:
/// of that commit, not of the branch. `base`: where the delivery says that the
/// work started; it counts only when main has the tip, and git finds no fork.
/// A branch with no commit of its own is in main too, and nothing is merged.
///
/// The rules are main's as they are now, or for work that main has, as they
/// were when it started: a check that came later was not missed.
fn script(project: &str, branch: &str, commit: &str, base: &str, since: &str) -> String {
    let (rev, none) = match commit {
        "" => (format!("refs/heads/{branch}"), format!("there is no branch {branch} in ~/{project}")),
        commit => (commit.to_string(), format!("the commit {commit} is not in ~/{project}")),
    };
    let name = if commit.is_empty() { branch } else { commit };
    format!(
        "cd -- ~/{project} || exit 1\n\
         {TRUNK}\n\
         tip=$(git rev-parse -q --verify '{rev}^{{commit}}') ||\n\
         {{ echo '{none}'; exit 1; }}\n\
         base=$(git rev-parse -q --verify \"refs/remotes/origin/$main^{{commit}}\") ||\n\
         {{ echo \"~/{project} has no origin/$main\"; exit 1; }}\n\
         fork=$(git merge-base $base $tip) || {{ echo \"{name} and origin's $main have no commit in common\"; exit 1; }}\n\
         merged= rules=$base\n\
         if [ $fork = $tip ]; then\n\
         start=$(git rev-parse -q --verify '{base}^{{commit}}')\n\
         if [ -n \"$start\" ] && [ $start != $tip ] && git merge-base --is-ancestor $start $tip; then fork=$start merged=merged\n\
         elif [ -n '{commit}' ]; then echo '{NO_BASE}'; merged=merged; fork=$(git rev-parse -q --verify \"$tip^\") || fork=$tip; fi\n\
         rules=$fork\n\
         fi\n\
         from=$fork why=\n\
         if [ -n '{since}' ]; then\n\
         since=$(git rev-parse -q --verify '{since}^{{commit}}')\n\
         if [ -z \"$since\" ]; then why='not in ~/{project} any more: it was rebased'\n\
         elif git merge-base --is-ancestor $since $tip; then from=$since\n\
         else why='not on {name} any more: it was rebased'; fi\n\
         fi\n\
         echo \"{HEAD} $main $fork $from $tip\"\n\
         echo \"{WHY} $why\"\n\
         echo \"{MAIN} $base $merged\"\n\
         found=$(\"$ETD_EXE\" check --evidence $rules $fork $tip 2>/dev/null) && printf '%s\\n' \"{FOUND}$found\"\n\
         git -c log.showSignature=false log --no-color --format='{COMMIT}%H %ct %s' -n {MAX_COMMITS} $from..$tip 2>/dev/null\n\
         list=$(git notes --ref={NOTES_REF} list 2>/dev/null)\n\
         notes() {{ while read -r commit tree; do case \"$list\" in *\" $tree\"*) \
         git notes --ref={NOTES_REF} show $tree 2>/dev/null | sed \"s/^/$1$commit /\";; esac; done; }}\n\
         git log --format='%H %T' $fork..$tip 2>/dev/null | notes '{CHECK}'\n\
         git log --format='%H %T' -n {USUAL_COMMITS} $base 2>/dev/null | notes '{USUAL}'\n\
         printf '\\netd-files\\n'\n\
         git diff --numstat -z -M $from $tip 2>/dev/null\n\
         printf '\\netd-diff\\n'\n\
         git diff --no-color --no-ext-diff --no-textconv -M -U3 $from $tip 2>/dev/null | head -c {}\n",
        MAX_DIFF + 1
    )
}

/// What `script` printed: the changes, without what the Board knows (`id`,
/// `machine`, `project`, `branch`, `delivered`, `reviewed`), and what
/// `etd check --evidence` found there.
fn parse(output: &str) -> Result<(Changes, Found), String> {
    let unreadable = |what: &str| {
        let start: String = output.trim().chars().take(300).collect();
        format!("the changes script printed no {what}: {start}")
    };
    let (lines, rest) = output.split_once(FILES).ok_or_else(|| unreadable("files"))?;
    let mut changes = Changes::default();
    let (mut stages, mut found, mut no_base) = (Stages::default(), None, false);
    for line in lines.lines() {
        if let Some(words) = line.strip_prefix(HEAD) {
            let mut words = words.split_whitespace().map(String::from);
            for field in [&mut changes.main, &mut changes.fork, &mut changes.from, &mut changes.tip] {
                *field = words.next().unwrap_or_default();
            }
        } else if let Some(why) = line.strip_prefix(WHY) {
            changes.since_why = why.trim().to_string();
        } else if let Some(words) = line.strip_prefix(MAIN) {
            let mut words = words.split_whitespace();
            stages.main_tip = words.next().unwrap_or_default().to_string();
            stages.merged = words.next().is_some();
        } else if let Some(json) = line.strip_prefix(FOUND) {
            found = serde_json::from_str::<Found>(json).ok();
        } else if line == NO_BASE {
            no_base = true;
        } else if let Some(commit) = line.strip_prefix(COMMIT) {
            let mut words = commit.splitn(3, ' ');
            if let (Some(id), Some(Ok(at))) = (words.next(), words.next().map(str::parse)) {
                changes.commits.push(Commit { id: id.into(), at, subject: words.next().unwrap_or_default().into() });
            }
        } else if let Some((commit, check)) = line.strip_prefix(CHECK).and_then(|l| note_line(l)) {
            changes.checks.push(CheckRun::new(commit, check));
        } else if let Some((_, check)) = line.strip_prefix(USUAL).and_then(|l| note_line(l)) {
            if !changes.usual.contains(&check.name) {
                changes.usual.push(check.name);
            }
        }
    }
    if changes.tip.is_empty() {
        return Err(unreadable("tip"));
    }
    let (files, rest) = numstat(rest).map_err(|e| unreadable(&format!("files it could read ({e})")))?;
    changes.files = files;
    let diff = rest.strip_prefix(DIFF).ok_or_else(|| unreadable("diff"))?;
    (changes.diff, changes.cut) = cut(diff);
    let mut found =
        found.unwrap_or_else(|| Found { why: "the etd on that machine is older and does not say".into(), ..Default::default() });
    if no_base {
        // One commit is shown; what its work was, and so what it needs, is not known.
        if found.needs.take().is_some() {
            changes.usual.clear();
        }
        found.why = "main has it, and the delivery does not say where the work started: only its last commit is shown".into();
    }
    (stages.release, stages.last_release, stages.why) = (found.release.clone(), found.last_release.clone(), found.why.clone());
    changes.stages = Some(stages);
    if let Some(needs) = &found.needs {
        changes.usual = needs.iter().filter(|n| !n.files.is_empty()).map(|n| n.name.clone()).collect();
    }
    Ok((changes, found))
}

/// The rows of the checks, and what the Board knows, in what the script found.
fn judged(known: Changes, (mut changes, found): (Changes, Found)) -> Changes {
    let said = known.delivery.as_ref().map(|d| d.ran.as_slice()).unwrap_or_default();
    let runs = [found.before, changes.checks.clone()].concat();
    changes.results = results(found.needs.as_deref(), &changes.usual, &runs, said, &changes.tip);
    let mut stages = changes.stages.take().unwrap_or_default();
    stages.verified = Verified::of(&changes.results, found.needs.is_some());
    stages.accepted = known.stages.and_then(|s| s.accepted);
    let Changes { id, machine, project, branch, delivered, reviewed, delivery, .. } = known;
    Changes { id, machine, project, branch, delivered, reviewed, delivery, stages: Some(stages), ..changes }
}

/// `<commit> <json>`: a check recorded on that commit's tree. A blank line,
/// or one that another program wrote: None.
fn note_line(line: &str) -> Option<(&str, Check)> {
    let (commit, json) = line.split_once(' ')?;
    Some((commit, serde_json::from_str(json).ok()?))
}

/// The records of `git diff --numstat -z -M`, and what comes after them:
/// `<added>\t<removed>\t<path>\0`, or for a rename `…\t\0<from>\0<path>\0`;
/// `-` for a binary file.
pub(crate) fn numstat(mut rest: &str) -> Result<(Vec<ChangedFile>, &str), String> {
    let count = |n: &str| match n {
        "-" => Ok(None),
        n => n.parse().map(Some).map_err(|_| format!("{n}: not a count")),
    };
    let mut files = vec![];
    while !rest.is_empty() && !rest.starts_with(DIFF) {
        let (added, after) = rest.split_once('\t').ok_or("a file with no counts")?;
        let (removed, after) = after.split_once('\t').ok_or("a file with one count")?;
        let (from, path, after) = match after.strip_prefix('\0') {
            Some(renamed) => {
                let (from, after) = path_in(renamed)?;
                let (path, after) = path_in(after)?;
                (from, path, after)
            }
            None => {
                let (path, after) = path_in(after)?;
                ("", path, after)
            }
        };
        files.push(ChangedFile { path: path.into(), from: from.into(), added: count(added)?, removed: count(removed)? });
        rest = after;
    }
    Ok((files, rest))
}

/// A path of `numstat`, and what follows it.
fn path_in(text: &str) -> Result<(&str, &str), String> {
    text.split_once('\0').ok_or_else(|| "a path that does not end".to_string())
}

/// `diff`, at most `MAX_DIFF` bytes: cut at the start of a file, and whether it was.
pub(crate) fn cut(diff: &str) -> (String, bool) {
    if diff.len() <= MAX_DIFF {
        return (diff.to_string(), false);
    }
    let end = diff.match_indices("\ndiff --git ").map(|(at, _)| at + 1).take_while(|at| *at <= MAX_DIFF).last().unwrap_or(0);
    (diff[..end].to_string(), true)
}

/// `changes` of the task that `known` says, from `since`: the script on the
/// agent's machine, and its answer. `commit`: of that one (`Action::Changes`).
pub(super) async fn changes(here: &Here<'_>, store: &Store, known: Changes, commit: &str, since: &str) -> Reply {
    let Changes { id, machine, project, branch, .. } = &known;
    let base = known.delivery.as_ref().map(|d| d.base.as_str()).unwrap_or_default();
    let names = session_ok(project) && (session_ok(branch) || !commit.is_empty());
    if !names || [commit, base, since].iter().any(|hash| tip_ok(hash).is_err()) {
        return Reply::Error { error: format!("#{id}: {project} / {branch}: not a safe repository or branch name") };
    }
    let script = script(project, branch, commit, base, since);
    let asked = exec_on(here, store, machine, &script, CHANGES_TIMEOUT);
    let error = match tokio::time::timeout(CHANGES_TIMEOUT, asked).await {
        Ok(Ok((Some(0), output))) => match parse(&output) {
            Ok(found) => return Reply::Changes { changes: judged(known, found) },
            Err(e) => e,
        },
        Ok(Ok((code, output))) => {
            let code = code.map_or("a signal".to_string(), |c| format!("exit {c}"));
            let output: String = output.trim().chars().take(1000).collect();
            format!("{code}: {}", if output.is_empty() { "no reason given" } else { &output })
        }
        Ok(Err(e)) if is_off(&e) => {
            let what = if commit.is_empty() { branch.as_str() } else { "the commit" };
            format!("{machine}, which has {what}, is off or asleep")
        }
        Ok(Err(e)) => format!("{e:#}"),
        Err(_) => format!("{machine} did not answer in {} s", CHANGES_TIMEOUT.as_secs()),
    };
    Reply::Error { error: format!("#{id}: {error}") }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use et_proto::board::{Ask, Caller, Change, Op};

    use super::super::gate::gate;
    use super::super::testing::{git, Hub};
    use super::*;

    #[test]
    fn parse_reads_what_the_script_prints() {
        let check = r#"{"name":"cargo test","cmd":"cargo test -p etd","code":0,"at":5,"secs":42,"by":"hub/task-7","tail":"ok"}"#;
        let output = format!(
            "{HEAD} main f0 f1 t9\n{WHY} \ncommit t9 1766650000 fix: the build\ncommit f1 1766640000 \n\
             check t9 {check}\ncheck t9 \ncheck t9 not json\nusual m1 {check}\nusual m2 {}\nusual m3 {check}\
             {FILES}3\t1\tsrc/a b.rs\0-\t-\tlogo.png\0\
             1\t0\t\0src/old.rs\0src/new\ndiff\n.rs\0\
             {DIFF}diff --git a/src/a b.rs b/src/a b.rs\n+x\n",
            check.replace("cargo test", "cargo clippy")
        );
        let (changes, _) = parse(&output).unwrap();
        assert_eq!((changes.main.as_str(), changes.fork.as_str(), changes.from.as_str(), changes.tip.as_str()), ("main", "f0", "f1", "t9"));
        assert_eq!(changes.since_why, "");
        let commits: Vec<(&str, u64, &str)> = changes.commits.iter().map(|c| (c.id.as_str(), c.at, c.subject.as_str())).collect();
        assert_eq!(commits, [("t9", 1766650000, "fix: the build"), ("f1", 1766640000, "")]);
        let run = CheckRun {
            commit: "t9".into(),
            name: "cargo test".into(),
            cmd: "cargo test -p etd".into(),
            code: 0,
            at: 5,
            secs: 42,
            by: "hub/task-7".into(),
            tail: "ok".into(),
        };
        assert_eq!(changes.checks, [run], "a blank line or another program's line is no check");
        assert_eq!(changes.usual, ["cargo test", "cargo clippy"]);
        let file = |path: &str, from: &str, added, removed| ChangedFile { path: path.into(), from: from.into(), added, removed };
        assert_eq!(
            changes.files,
            [
                file("src/a b.rs", "", Some(3), Some(1)),
                file("logo.png", "", None, None),
                file("src/new\ndiff\n.rs", "src/old.rs", Some(1), Some(0))
            ]
        );
        assert_eq!((changes.diff.as_str(), changes.cut), ("diff --git a/src/a b.rs b/src/a b.rs\n+x\n", false));

        // No files, and since was not on the branch.
        let output = format!("{HEAD} main f0 f0 t9\n{WHY} not on task-7 any more: it was rebased{FILES}{DIFF}");
        let (changes, _) = parse(&output).unwrap();
        assert_eq!(
            (changes.since_why.as_str(), changes.files.len(), changes.diff.as_str()),
            ("not on task-7 any more: it was rebased", 0, "")
        );
        // An error, or an older etd's output: said, not read as empty.
        assert!(parse("fatal: not a git repository").unwrap_err().contains("not a git repository"));
        assert!(parse(&format!("{HEAD} main f0 f0 t9{FILES}1\t2")).is_err());
    }

    #[test]
    fn a_long_diff_is_cut_at_the_start_of_a_file() {
        let file = |name: &str, lines: usize| format!("diff --git a/{name} b/{name}\n{}", "+line of the file\n".repeat(lines));
        let (diff, cut) = super::cut(&(file("a", 10) + &file("b", 20)));
        assert!(!cut && diff.contains("a/b"));
        let lines = MAX_DIFF / 18;
        let long = file("a", 10) + &file("b", lines / 2) + &file("c", lines);
        let (diff, cut) = super::cut(&long);
        assert!(cut && diff.ends_with("+line of the file\n") && diff.contains("a/b") && !diff.contains("a/c"), "{}", diff.len());
        // The first file alone is too long: nothing.
        assert_eq!(super::cut(&file("a", lines + 10)), (String::new(), true));
    }

    /// `changes` on real repositories: two commits on the branch, a rename, a
    /// binary file, a check on the tip's tree and the usual ones of main;
    /// from the first commit, and from one that the branch does not have.
    #[tokio::test]
    async fn changes_of_a_branch_on_real_repositories() {
        let hub = Hub::new().await;
        hub.repository();
        let (repo, tree) = (hub.at("etd"), hub.at("etd-task-1"));
        let head = |dir: &Path, name: &str| {
            let out = std::process::Command::new("git").arg("-C").arg(dir).args(["rev-parse", name]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let commit = |dir: &Path, message: &str| {
            git(dir, &["add", "-A"]);
            git(dir, &["commit", "-q", "-m", message]);
            head(dir, "HEAD")
        };
        let checked = |dir: &Path, tree: &str, check: &str| {
            let line = format!(r#"{{"name":"{check}","cmd":"{check}","code":0,"at":5,"secs":1,"by":"hub/task-1","tail":"ok"}}"#);
            git(dir, &["notes", "--ref", NOTES_REF, "append", "-m", &line, tree]);
        };
        // Main: a file to rename, with a check that the project runs.
        std::fs::write(repo.join("old.rs"), "fn main() {}\n".repeat(20)).unwrap();
        let main = commit(&repo, "the old file");
        checked(&repo, &head(&repo, "HEAD^{tree}"), "cargo clippy");
        git(&repo, &["push", "-q", "origin", "HEAD:main"]);
        git(&repo, &["fetch", "-q", "origin"]);
        git(&tree, &["rebase", "-q", "origin/main"]);
        // The branch: the rename and a binary file, then a change with its check.
        std::fs::rename(tree.join("old.rs"), tree.join("new.rs")).unwrap();
        std::fs::write(tree.join("logo.png"), [0u8, 159, 146, 150, 0, 1]).unwrap();
        let first = commit(&tree, "rename and logo");
        std::fs::write(tree.join("a.txt"), "a\nb\n").unwrap();
        let tip = commit(&tree, "fix: the build");
        checked(&tree, &head(&tree, "HEAD^{tree}"), "cargo test");
        hub.delivered("hub").await;
        hub.store.board.lock().await.tasks[0].reviewed = first.clone();

        let ask = |since: &str| hub.ask(Op::Changes { id: 1, since: since.into() });
        let Reply::Changes { changes } = ask("").await else { panic!() };
        assert_eq!((changes.id, changes.machine.as_str(), changes.project.as_str(), changes.branch.as_str()), (1, "hub", "etd", "task-1"));
        assert_eq!((changes.main.as_str(), changes.fork.as_str(), changes.from.as_str()), ("main", main.as_str(), main.as_str()));
        assert_eq!((changes.tip.as_str(), changes.reviewed.as_str(), changes.since_why.as_str()), (tip.as_str(), first.as_str(), ""));
        let subjects: Vec<&str> = changes.commits.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects, ["fix: the build", "rename and logo", "two"]);
        let file = |path: &str, from: &str, added, removed| ChangedFile { path: path.into(), from: from.into(), added, removed };
        assert_eq!(
            changes.files,
            [file("a.txt", "", Some(2), Some(0)), file("logo.png", "", None, None), file("new.rs", "old.rs", Some(0), Some(0))]
        );
        assert!(
            changes.diff.starts_with("diff --git a/a.txt b/a.txt\n") && changes.diff.contains("rename from old.rs"),
            "{}",
            changes.diff
        );
        assert!(!changes.cut);
        // "two" changes nothing: it has main's tree, and so its check.
        let two = head(&tree, "HEAD~2");
        let checks: Vec<(&str, &str)> = changes.checks.iter().map(|c| (c.commit.as_str(), c.name.as_str())).collect();
        assert_eq!(checks, [(tip.as_str(), "cargo test"), (two.as_str(), "cargo clippy")]);
        assert_eq!(changes.usual, ["cargo clippy"]);

        // Since the first commit: only the second, but the checks of all.
        let Reply::Changes { changes } = ask(&first).await else { panic!() };
        assert_eq!((changes.from.as_str(), changes.commits.len(), changes.files.len()), (first.as_str(), 1, 1));
        assert_eq!(changes.checks.len(), 2);

        // A commit that is not on the branch (it was rebased): all of it, and why.
        std::fs::write(repo.join("e.txt"), "e\n").unwrap();
        let elsewhere = commit(&repo, "elsewhere");
        let Reply::Changes { changes } = ask(&elsewhere).await else { panic!() };
        assert_eq!((changes.from.as_str(), changes.since_why.as_str()), (main.as_str(), "not on task-1 any more: it was rebased"));
        let Reply::Changes { changes } = ask(&"f".repeat(40)).await else { panic!() };
        assert_eq!((changes.from.as_str(), changes.since_why.as_str()), (main.as_str(), "not in ~/etd any more: it was rebased"));

        // Read-only: the branch and the checkouts are as they were. Any caller asks.
        assert_eq!((head(&repo, "task-1"), head(&repo, "HEAD")), (tip.clone(), elsewhere));
        let agent = Caller::Agent { session: "other".into(), claude_session: String::new(), project: "etd".into(), cwd: String::new() };
        let reply = gate(&hub.here(), Ask { by: agent, op: Op::Changes { id: 1, since: String::new() } }, "hub", false).await;
        assert!(matches!(reply, Reply::Changes { .. }), "{reply:?}");

        // A bad since, a task on main, a branch that is gone.
        assert!(matches!(ask("HEAD; rm -rf ~").await, Reply::Error { error } if error.contains("not a commit hash")));
        git(&tree, &["switch", "-q", "--detach"]);
        git(&repo, &["branch", "-q", "-D", "task-1"]);
        let Reply::Error { error } = ask("").await else { panic!() };
        assert_eq!(error, "#1: exit 1: there is no branch task-1 in ~/etd");
        hub.store.board.lock().await.tasks[0].branch.clear();
        let Reply::Error { error } = ask("").await else { panic!() };
        assert_eq!(error, "#1 has no branch: its work goes to main, and no delivery names its commit");
    }

    /// After the Accept the branch goes, and `changes` still answers, from the
    /// commit that was merged; the rows of an agent's machine whose etd is
    /// older (here: it does not know `etd check --evidence`) say that what is
    /// required is not known, not that all is well.
    #[tokio::test]
    async fn changes_of_an_accepted_task_whose_branch_is_gone() {
        let hub = Hub::new().await;
        hub.repository();
        let (repo, tree) = (hub.at("etd"), hub.at("etd-task-1"));
        let head = |dir: &Path, name: &str| {
            let out = std::process::Command::new("git").arg("-C").arg(dir).args(["rev-parse", name]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        std::fs::write(tree.join("a.txt"), "a\n").unwrap();
        git(&tree, &["add", "a.txt"]);
        git(&tree, &["commit", "-q", "-m", "three"]);
        let line = r#"{"name":"cargo test","cmd":"cargo test","code":0,"at":5,"secs":1,"by":"hub/task-1","tail":"ok"}"#;
        git(&tree, &["notes", "--ref", NOTES_REF, "append", "-m", line, "HEAD^{tree}"]);
        let (base, tip) = (head(&repo, "HEAD"), head(&tree, "HEAD"));
        hub.delivered("hub").await;
        let said = et_proto::evidence::Delivery { source: tip.clone(), base: base.clone(), machine: "hub".into(), ..Default::default() };
        hub.store.board.lock().await.tasks[0].delivery = Some(said);

        let Reply::Changed { task } = hub.change(1, Change::Accept { tip: tip.clone() }).await else { panic!() };
        assert_eq!(task.accepted.as_ref().map(|a| a.tip.as_str()), Some(tip.as_str()), "the whole hash");
        assert_eq!(task.accepted, hub.task().await.accepted);
        git(&tree, &["switch", "-q", "--detach"]);
        git(&repo, &["branch", "-q", "-D", "task-1"]);

        let look = || hub.ask(Op::Changes { id: 1, since: String::new() });
        let Reply::Changes { changes } = look().await else { panic!() };
        assert_eq!((changes.fork.as_str(), changes.tip.as_str(), changes.commits.len()), (base.as_str(), tip.as_str(), 2));
        assert!(changes.diff.contains("+a"), "{}", changes.diff);
        let stages = changes.stages.unwrap();
        assert!(stages.merged && stages.accepted.is_some() && stages.release.is_empty());
        assert_eq!((stages.verified, stages.why.as_str()), (Verified::Unknown, "the etd on that machine is older and does not say"));
        use et_proto::evidence::{Class, State};
        let rows: Vec<_> = changes.results.iter().map(|r| (r.name.as_str(), r.class, r.state)).collect();
        assert_eq!(rows, [("cargo test", Class::Usual, State::Passed)], "as it was before the rules");

        // The delivery does not say where the work started: one commit, and it says so.
        hub.store.board.lock().await.tasks[0].delivery.as_mut().unwrap().base.clear();
        let Reply::Changes { changes } = look().await else { panic!() };
        let stages = changes.stages.unwrap();
        assert_eq!((changes.commits.len(), stages.verified), (1, Verified::Unknown));
        assert!(stages.why.contains("does not say where the work started"), "{}", stages.why);
    }

    /// A branch that has no commit yet is in main as it is: nothing is merged.
    #[tokio::test]
    async fn a_branch_without_a_commit_of_its_own_has_no_changes() {
        let hub = Hub::new().await;
        hub.repository();
        git(&hub.at("etd-task-1"), &["reset", "-q", "--hard", "origin/main"]);
        hub.delivered("hub").await;
        let Reply::Changes { changes } = hub.ask(Op::Changes { id: 1, since: String::new() }).await else { panic!() };
        assert_eq!((changes.commits.len(), changes.files.len(), changes.stages.unwrap().merged), (0, 0, false));
    }
}
