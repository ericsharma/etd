//! What a checkout says of a change (Board #405, et-proto `evidence`): which
//! named checks it needs, by the project's `.etd/checks.json`, and which
//! release tag has it. `etd check --expected` shows an agent before its
//! commit what the owner's review will ask for; `etd check --evidence` is the
//! same for the script of op `changes` (`board/changes.rs`), as one line of
//! JSON. Both only read.
use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::Context;
use et_proto::evidence::{results, CheckResult, Class, Found, Need, Rule, Rules, State, RULES_FILE};
use et_proto::review::{Check, CheckRun, NOTES_REF};

use crate::check::tree;

/// `git <args>` in `dir`: its output when it exits with 0, or with 1 and says
/// nothing (`git grep` that finds nothing); else what it said.
fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut git = Command::new("git");
    git.arg("--no-optional-locks").arg("-C").arg(dir).args(args).stdin(Stdio::null());
    let out = git.output().map_err(|e| format!("git: {e}"))?;
    let said = String::from_utf8_lossy(&out.stderr);
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Some(1) if said.trim().is_empty() => Ok(String::new()),
        _ => Err(format!("git {} said: {}", args[0], said.lines().last().unwrap_or("nothing").trim())),
    }
}

/// The names in a `-z` list.
fn names(list: &str) -> impl Iterator<Item = &str> {
    list.split('\0').filter(|n| !n.is_empty())
}

/// The project's rules as commit `at` has them. None: it has no such file.
fn rules(dir: &Path, at: &str) -> Result<Option<Rules>, String> {
    if git(dir, &["ls-tree", "--name-only", at, "--", RULES_FILE])?.trim().is_empty() {
        return Ok(None);
    }
    Rules::read(&git(dir, &["cat-file", "blob", &format!("{at}:{RULES_FILE}")])?).map(Some)
}

/// The files changed between two commits or trees. A renamed file counts by
/// both names.
fn changed(dir: &Path, from: &str, to: &str) -> Result<BTreeSet<String>, String> {
    let list = git(dir, &["diff", "--name-only", "--no-renames", "-z", from, to, "--"])?;
    Ok(names(&list).map(String::from).collect())
}

/// The project's checks, with the files changed between `from` and `to` (a
/// commit or a tree) that need each.
fn needs(dir: &Path, rules: &Rules, from: &str, to: &str) -> Result<Vec<Need>, String> {
    let changed: Vec<String> = changed(dir, from, to)?.into_iter().collect();
    // The files with a rule's words, before or after the change.
    let mut with: Vec<(&Rule, BTreeSet<String>)> = vec![];
    for rule in rules.checks.iter().filter(|r| !r.code.words.is_empty()) {
        let mut files = BTreeSet::new();
        for at in [from, to] {
            let mut args = vec!["grep", "-I", "-l", "-z", "-F"];
            rule.code.words.iter().for_each(|w| args.extend(["-e", w]));
            args.extend([at, "--"]);
            let found = git(dir, &args)?;
            files.extend(names(&found).filter_map(|n| n.strip_prefix(at)?.strip_prefix(':')).map(String::from));
        }
        with.push((rule, files));
    }
    Ok(rules.needs(&changed, |rule, file| with.iter().any(|(r, files)| *r == rule && files.contains(file))))
}

/// The first release tag that has `tip`, and the newest one: by their time,
/// and those of one second by their number.
fn releases(dir: &Path, rules: &Rules, tip: &str) -> Result<(String, String), String> {
    let first = |order: [&str; 2], with: &[&str]| {
        let args = [&["tag", "--list"], &order[..], with].concat();
        let args: Vec<&str> = args.into_iter().chain(rules.releases.iter().map(String::as_str)).collect();
        git(dir, &args).map(|tags| tags.lines().next().unwrap_or_default().to_string())
    };
    // git sorts by the last one first.
    let has = first(["--sort=version:refname", "--sort=creatordate"], &["--contains", tip])?;
    Ok((has, first(["--sort=-version:refname", "--sort=-creatordate"], &[])?))
}

/// `etd check --evidence <rules> <from> <tip>`: the rules as commit `at` has
/// them, for the change `from..tip`.
pub fn found(dir: &Path, at: &str, from: &str, tip: &str) -> Found {
    let (rules, needs, why) = match rules(dir, at) {
        Ok(Some(rules)) => match needs(dir, &rules, from, tip) {
            Ok(needs) => (rules, Some(needs), String::new()),
            Err(why) => (rules, None, why),
        },
        Ok(None) => (Rules::read("{}").expect("no rules"), None, format!("the project has no {RULES_FILE} there")),
        Err(why) => (Rules::read("{}").expect("no rules"), None, why),
    };
    let before = before_rebase(dir, from, tip).unwrap_or_default();
    match releases(dir, &rules, tip) {
        Ok((release, last_release)) => Found { needs, why, release, last_release, before },
        Err(e) => Found { needs, why: if why.is_empty() { e } else { why }, before, ..Default::default() },
    }
}

/// The commit of origin's main branch, as `dir` last saw it.
pub(crate) fn origin_main(dir: &Path) -> Option<String> {
    let commit = |branch: String| git(dir, &["rev-parse", "-q", "--verify", &format!("refs/remotes/origin/{branch}^{{commit}}")]).ok();
    crate::board::trunks(dir).into_iter().filter_map(commit).map(|c| c.trim().to_string()).find(|c| !c.is_empty())
}

/// The trees that `etd check` recorded something on.
fn noted(dir: &Path) -> BTreeSet<String> {
    // `<note> <tree>`
    let list = git(dir, &["notes", "--ref", NOTES_REF, "list"]).unwrap_or_default();
    list.lines().filter_map(|l| l.split_whitespace().nth(1)).map(String::from).collect()
}

/// What it recorded on `tree`, as runs of `commit`.
fn runs_on(dir: &Path, commit: &str, tree: &str) -> Result<Vec<CheckRun>, String> {
    let notes = git(dir, &["notes", "--ref", NOTES_REF, "show", tree])?;
    Ok(notes.lines().filter_map(|l| serde_json::from_str::<Check>(l).ok()).map(|c| CheckRun::new(commit, c)).collect())
}

/// What `etd check` recorded on the trees of the commits `from..to`: of the
/// newest commit first, as `results` takes them.
fn runs(dir: &Path, from: &str, to: &str) -> Result<Vec<CheckRun>, String> {
    let noted = noted(dir);
    let mut runs = vec![];
    for line in git(dir, &["log", "--format=%H %T", &format!("{from}..{to}"), "--"])?.lines() {
        let Some((commit, tree)) = line.split_once(' ').filter(|(_, tree)| noted.contains(*tree)) else { continue };
        runs.extend(runs_on(dir, commit, tree)?);
    }
    Ok(runs)
}

/// How many checked commits `before_rebase` looks at, the newest first.
const MAX_BEFORE: usize = 50;

/// What `etd check` recorded on the work `from..tip` (a commit or a tree) as
/// it was before a rebase that brought only others' commits, none of which
/// changes a file of the work (Board #474): the same files with the same
/// content, from an earlier commit of main. Of each check only its last run,
/// by when it ran: commits made in one second say no order. The reflogs have
/// those commits, also when they were made in another worktree.
fn before_rebase(dir: &Path, from: &str, tip: &str) -> Result<Vec<CheckRun>, String> {
    let work = changed(dir, from, tip)?;
    let now = git(dir, &["rev-parse", "-q", "--verify", &format!("{tip}^{{tree}}")])?;
    let noted = noted(dir);
    if work.is_empty() || noted.is_empty() {
        return Ok(vec![]);
    }
    let all = git(dir, &["rev-list", "--no-walk", "--reflog", "--format=%H %T"])?;
    let checked = all.lines().filter_map(|l| l.split_once(' ')).filter(|(_, tree)| *tree != now.trim() && noted.contains(*tree));
    let mut last: Vec<CheckRun> = vec![];
    for (commit, tree) in checked.take(MAX_BEFORE) {
        let base = git(dir, &["merge-base", from, commit])?;
        let base = base.trim();
        if !base.is_empty()
            && changed(dir, base, commit)? == work
            && changed(dir, base, from)?.is_disjoint(&work)
            && changed(dir, commit, tip)?.is_disjoint(&work)
        {
            for run in runs_on(dir, commit, tree)? {
                match last.iter_mut().find(|l| (&l.name, &l.cmd) == (&run.name, &run.cmd)) {
                    // In the same second: the later line of one commit, else the one that failed.
                    Some(l) if run.at > l.at || (run.at == l.at && (run.commit == l.commit || run.code != 0)) => *l = run,
                    Some(_) => {}
                    None => last.push(run),
                }
            }
        }
    }
    Ok(last)
}

/// The check has no run on this exact state, and passed on the same work
/// before a rebase (`before`): that result still counts for a delivery.
fn kept<'a>(row: &'a CheckResult, before: &[CheckRun]) -> Option<&'a CheckRun> {
    let run = row.run.as_ref().filter(|run| row.state == State::Older && run.code == 0)?;
    before.iter().any(|b| b.commit == run.commit).then_some(run)
}

/// The required checks of a delivery of commit `source` that did not pass on
/// its exact tree, as the owner's review will find them in this checkout
/// (Board #446): failed, missing, or run on another state, but for the same
/// work before a rebase onto others' commits (`before_rebase`). Its work is from
/// where it left origin's main, by main's rules; when main has it already,
/// from `base`, by the rules there (the script of op `changes` does the
/// same). None: the project has no rules there.
pub(crate) fn unmet(dir: &Path, source: &str, base: &str) -> Result<Option<Vec<CheckResult>>, String> {
    // git looks for the rules and their words from the folder it runs in: in
    // one below the top it finds none (Board #478).
    let top = git(dir, &["rev-parse", "--show-toplevel"])?;
    let dir = Path::new(top.trim_end_matches('\n'));
    let main = origin_main(dir).ok_or("this checkout has no origin/main")?;
    let fork = git(dir, &["merge-base", &main, source])?.trim().to_string();
    let (from, at) = if fork == source { (base, base) } else { (fork.as_str(), main.as_str()) };
    if from.is_empty() {
        return Err(format!("nothing says where the work of {source} started"));
    }
    let Some(rules) = rules(dir, at)? else { return Ok(None) };
    let needs = needs(dir, &rules, from, source)?;
    let before = before_rebase(dir, from, source).unwrap_or_default();
    let rows = results(Some(&needs), &[], &[before.clone(), runs(dir, from, source)?].concat(), &[], source);
    let holds = |r: &CheckResult| r.class == Class::Required && r.state != State::Passed && kept(r, &before).is_none();
    Ok(Some(rows.into_iter().filter(holds).collect()))
}

/// `etd check --expected`: the checks that the change since origin's main
/// needs, committed or not, and how each stands on this exact state.
pub fn expected(dir: &Path) -> anyhow::Result<()> {
    let (top, tree) = tree(dir).map_err(anyhow::Error::msg)?;
    let main = origin_main(&top).context("this checkout has no origin/main")?;
    let fork = git(&top, &["merge-base", &main, "HEAD"]).map_err(anyhow::Error::msg)?.trim().to_string();
    let Some(rules) = rules(&top, &main).map_err(anyhow::Error::msg)? else {
        println!("origin's main has no {RULES_FILE}: this project does not say which checks a change needs");
        return Ok(());
    };
    let needs = needs(&top, &rules, &fork, &tree).map_err(anyhow::Error::msg)?;
    let notes = git(&top, &["notes", "--ref", NOTES_REF, "show", &tree]).unwrap_or_default();
    let mut runs = before_rebase(&top, &fork, &tree).unwrap_or_default();
    let before = runs.clone();
    runs.extend(notes.lines().filter_map(|l| serde_json::from_str::<Check>(l).ok()).map(|c| CheckRun::new(&tree, c)));
    let rows = results(Some(&needs), &[], &runs, &[], &tree);
    let required: Vec<_> = rows.iter().filter(|r| r.class == Class::Required).collect();
    let short = |hash: &str| hash.chars().take(7).collect::<String>();
    println!("The change since {} needs {} checks; on this exact state (tree {}):", short(&fork), required.len(), short(&tree));
    for row in required {
        let more = if row.more == 0 { String::new() } else { format!(" and {} more", row.more) };
        let kept = kept(row, &before).map(|run| format!("passed on {}, before the rebase: it counts", short(&run.commit)));
        println!("  {:<18} {}  ({}{more})", row.name, kept.as_deref().unwrap_or(row.state.word()), row.files.join(", "));
        if row.state != State::Passed && kept.is_none() && !row.how.is_empty() {
            println!("  {:<18} {}", "", row.how);
        }
    }
    Ok(())
}

/// `etd check --evidence <rules> <from> <tip>`, in the current folder.
pub fn cli(words: &[&str]) -> anyhow::Result<()> {
    let [at, from, tip] = words else { anyhow::bail!("etd check --evidence <rules' commit> <from> <tip>") };
    for commit in [at, from, tip] {
        let hex = !commit.is_empty() && et_proto::board::tip_ok(commit).is_ok();
        hex.then_some(()).with_context(|| format!("{commit}: not a commit hash"))?;
    }
    println!("{}", serde_json::to_string(&found(&std::env::current_dir()?, at, from, tip))?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULES: &str = r#"{"checks":[
        {"name":"tests","run":"t","cmd":"t","paths":["*.rs"]},
        {"name":"mac","run":"m","cmd":"m","paths":["apple/*"],"code":{"paths":["*.rs"],"words":["target_os","cfg(unix"]}}]}"#;

    /// On a real repository: the rules are those of the commit asked, a word
    /// in the text before or after counts, a rename counts by both names, and
    /// a tag is found only when it has the commit.
    #[test]
    fn a_change_needs_what_the_rules_of_main_say_of_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let mut git = Command::new("git");
            git.arg("-C").arg(repo).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"]);
            let out = git.args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let write = |file: &str, text: &str| {
            std::fs::create_dir_all(repo.join(file).parent().unwrap()).unwrap();
            std::fs::write(repo.join(file), text).unwrap();
        };
        let commit = |message: &str| {
            git(&["add", "-A"]);
            git(&["commit", "-q", "--allow-empty", "-m", message]);
            git(&["rev-parse", "HEAD"])
        };
        let needed = |found: &Found| -> Vec<(String, Vec<String>)> {
            let needs = found.needs.clone().unwrap_or_else(|| panic!("{}", found.why));
            needs.into_iter().filter(|n| !n.files.is_empty()).map(|n| (n.name, n.files)).collect()
        };
        let of = |name: &str, files: &[&str]| (name.to_string(), files.iter().map(|f| f.to_string()).collect::<Vec<_>>());
        git(&["init", "-q"]);
        write("a.rs", "#[cfg(target_os = \"macos\")]\nfn a() {}\n");
        write("apple/x.swift", "let a = 1\nlet b = 2\nlet c = 3\n");
        write("README.md", "target_os\n");
        let bare = commit("no rules");
        write(RULES_FILE, RULES);
        let main = commit("rules");
        git(&["tag", "v0.0.1"]);
        git(&["tag", "nightly"]);

        // Text alone, though it has the word: nothing.
        write("README.md", "target_os, and more\n");
        let docs = commit("docs");
        let got = found(repo, &main, &main, &docs);
        assert_eq!((needed(&got), got.release.as_str(), got.last_release.as_str()), (vec![], "", "v0.0.1"), "not released yet");
        // The word goes away: the text before had it. A new file without it.
        write("a.rs", "fn a() {}\n");
        write("b c.rs", "fn b() {}\n");
        let code = commit("code");
        assert_eq!(needed(&found(repo, &main, &docs, &code)), [of("tests", &["a.rs", "b c.rs"]), of("mac", &["a.rs"])]);
        // Out of the folder that a rule names.
        git(&["mv", "apple/x.swift", "x.swift"]);
        let moved = commit("move");
        assert_eq!(needed(&found(repo, &main, &code, &moved)), [of("mac", &["apple/x.swift"])]);

        // A branch that takes a rule out: main's still holds.
        write(RULES_FILE, r#"{"checks":[],"releases":["app-*"]}"#);
        write("d.rs", "");
        let tip = commit("fewer checks");
        assert_eq!(needed(&found(repo, &main, &moved, &tip)), [of("tests", &["d.rs"])]);

        // Released: the first tag that has it, by the rules' own names.
        git(&["tag", "v0.0.2"]);
        let got = found(repo, &main, &moved, &tip);
        assert_eq!((got.release.as_str(), got.last_release.as_str()), ("v0.0.2", "v0.0.2"));
        let got = found(repo, &tip, &moved, &tip);
        assert_eq!((got.release.as_str(), got.last_release.as_str()), ("", ""), "its releases are app-*");

        // Not known, and why.
        let got = found(repo, &bare, &moved, &tip);
        assert!(got.needs.is_none() && got.why.contains("has no .etd/checks.json"), "{got:?}");
        assert_eq!(got.release, "v0.0.2", "v* without rules");
        write(RULES_FILE, "{oops");
        let broken = commit("broken");
        let got = found(repo, &broken, &moved, &tip);
        assert!(got.needs.is_none() && got.why.starts_with(".etd/checks.json: "), "{got:?}");
        assert!(found(repo, &main, &"f".repeat(40), &tip).needs.is_none());
    }

    /// Board #474: a rebase that brings only others' commits, none of which
    /// changes a file of the work, keeps its results, also when it was made
    /// in another worktree. Every other new state has none.
    #[test]
    fn a_rebase_that_changes_no_file_of_the_work_keeps_its_results() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, slot) = (&dir.path().join("app"), &dir.path().join("app-slot-1"));
        std::fs::create_dir(repo).unwrap();
        let git = |at: &Path, args: &[&str]| {
            let mut git = Command::new("git");
            git.arg("-C").arg(at).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"]);
            // All in one second: a commit's time does not say which run is the last.
            git.env("GIT_COMMITTER_DATE", "@1766000000 +0000");
            let out = git.args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let commit = |at: &Path, file: &str, text: &str| {
            std::fs::create_dir_all(at.join(file).parent().unwrap()).unwrap();
            std::fs::write(at.join(file), text).unwrap();
            git(at, &["add", "-A"]);
            git(at, &["commit", "-q", "-m", file]);
            git(at, &["rev-parse", "HEAD"])
        };
        let lines = |first: &str, last: &str| format!("{first}\n{}{last}\n", "same\n".repeat(20));
        // Others work in `repo`, on main; the work is in the slot, with no branch.
        let others = |file: &str, text: &str| {
            let main = commit(repo, file, text);
            git(repo, &["update-ref", "refs/remotes/origin/main", &main]);
            main
        };
        let clock = std::cell::Cell::new(1);
        let ran = |code: i32| {
            let at = clock.replace(clock.get() + 1);
            let check = Check { name: "tests".into(), cmd: "t".into(), code, at, secs: 2, by: "m/a".into(), tail: "ok".into() };
            git(slot, &["notes", "--ref", NOTES_REF, "append", "-m", &serde_json::to_string(&check).unwrap(), "HEAD^{tree}"]);
        };
        let rebased = || {
            git(slot, &["rebase", "-q", "origin/main"]);
            git(slot, &["rev-parse", "HEAD"])
        };
        let held = |tip: &str| unmet(slot, tip, "").unwrap().unwrap().into_iter().map(|r| r.state).collect::<Vec<_>>();
        git(repo, &["init", "-q"]);
        others(RULES_FILE, RULES);
        others("a.rs", &lines("one", "end"));
        git(repo, &["worktree", "add", "-q", "--detach", slot.to_str().unwrap()]);

        // Checked, then twice onto others' commits.
        let checked = commit(slot, "a.rs", &lines("mine", "end"));
        ran(0);
        assert_eq!(held(&checked), []);
        others("b.rs", "");
        assert_eq!(held(&rebased()), []);
        let main = others("c.rs", "");
        let tip = rebased();
        assert_eq!(held(&tip), []);
        // The review reads it in the main checkout: there it is of the commit before.
        let found = found(repo, &main, &main, &tip);
        assert_eq!(found.before.iter().map(|r| (r.name.as_str(), r.commit.as_str())).collect::<Vec<_>>(), [("tests", checked.as_str())]);
        let rows = results(found.needs.as_deref(), &[], &found.before, &[], &tip);
        assert_eq!((rows[0].state, rows[0].run.as_ref().unwrap().commit.as_str()), (State::Older, checked.as_str()));

        // It failed after the rebase: that counts, not what passed before.
        ran(1);
        assert_eq!(held(&tip), [State::Failed]);
        others("d.rs", "");
        assert_eq!(held(&rebased()), [State::Older], "its last run on this work failed");
        // One more edit of the work: another state.
        ran(0);
        let edited = commit(slot, "a.rs", &lines("mine too", "end"));
        others("e.rs", "");
        assert_eq!((held(&edited), held(&rebased())), (vec![State::Older], vec![State::Missing]));
        // A new file in it: not what was checked.
        ran(0);
        commit(slot, "f.rs", "");
        others("g.rs", "");
        assert_eq!(held(&rebased()), [State::Missing]);
        // Others changed a file of it, though git could merge the two.
        ran(0);
        others("a.rs", &lines("one", "theirs"));
        let tip = rebased();
        assert_eq!(std::fs::read_to_string(slot.join("a.rs")).unwrap(), lines("mine too", "theirs"));
        assert_eq!(held(&tip), [State::Missing]);
    }
}
