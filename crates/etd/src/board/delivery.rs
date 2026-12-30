//! `etd task deliver` and `etd task done` with what the delivery says in
//! fields (Board #405, et-proto `evidence`): the commit and where its work
//! started, from this folder's repository, and what the agent names. The text
//! has all of it too, for an app or a Board that does not know the fields.
use std::path::Path;

use anyhow::{bail, Context};
use et_proto::board::Caller;
use et_proto::evidence::{CheckResult, Class, Delivery, Dependency, Said, Stages, State, Verified};

use super::cli::ago;
use super::git::git;

/// The options of the two commands, as they were typed.
#[derive(Default)]
pub(super) struct Options {
    pub(super) commit: Option<String>,
    pub(super) base: Option<String>,
    pub(super) depends: Vec<String>,
    pub(super) ran: Vec<String>,
    pub(super) skipped: Vec<String>,
    pub(super) compat: Option<String>,
    pub(super) risks: Vec<String>,
    pub(super) focus: Vec<String>,
    /// `--shot <file>[: <caption>]` (Board #449).
    pub(super) shots: Vec<String>,
}

impl Options {
    pub(super) fn any(&self) -> bool {
        let Options { commit, base, depends, ran, skipped, compat, risks, focus, shots } = self;
        commit.is_some() || base.is_some() || compat.is_some() || [depends, ran, skipped, risks, focus, shots].iter().any(|o| !o.is_empty())
    }
}

/// `git <args>` in `dir`: its one line, None when it fails or says nothing.
fn line(dir: &Path, args: &[&str]) -> Option<String> {
    git(dir, args).ok().flatten().filter(|l| !l.is_empty())
}

fn commit(dir: &Path, rev: &str) -> Option<String> {
    line(dir, &["rev-parse", "-q", "--verify", &format!("{rev}^{{commit}}")])
}

/// `<name>=<text>`; without `=`, the name alone when `alone`.
fn said(option: &str, word: &str, alone: bool) -> anyhow::Result<Said> {
    let (name, text) = match word.split_once('=') {
        Some((name, text)) => (name.trim(), text.trim()),
        None if alone => (word.trim(), ""),
        None => bail!("{option} \"{word}\": write it as <name>=<text>"),
    };
    if name.is_empty() || (text.is_empty() && !alone) {
        bail!("{option} \"{word}\": write it as <name>=<text>");
    }
    Ok(Said { name: name.into(), text: text.into() })
}

/// The submodules of `source`: what it is built with, as git has it.
fn submodules(dir: &Path, source: &str) -> Vec<Dependency> {
    let listed = std::process::Command::new("git").arg("-C").arg(dir).args(["ls-tree", "-r", "-z", "--full-tree", source]).output();
    let listed = listed.map(|out| String::from_utf8_lossy(&out.stdout).into_owned()).unwrap_or_default();
    // `160000 commit <hash>\t<path>`
    let link = |entry: &str| {
        let (hash, path) = entry.strip_prefix("160000 commit ")?.split_once('\t')?;
        Some(Dependency { name: path.into(), revision: hash.into() })
    };
    listed.split('\0').filter_map(link).collect()
}

/// What goes to the Board for `text` (`-m`) and `options`: the text, and the
/// same in fields. `tip`: the delivered branch's (empty: none, or `done`).
/// Without a commit and without options, the text alone, as ever: that a
/// folder is at some commit does not say that the work is in it.
pub(super) fn of(dir: &Path, text: String, tip: &str, options: &Options) -> anyhow::Result<(String, Option<Box<Delivery>>)> {
    if tip.is_empty() && !options.any() {
        return Ok((text, None));
    }
    let named = match &options.commit {
        Some(rev) => commit(dir, rev).with_context(|| format!("--commit {rev}: no such commit in this folder's repository"))?,
        None => tip.to_string(),
    };
    if !tip.is_empty() && named != tip {
        bail!("--commit is {}, but the branch to deliver is at {}: deliver the branch as it is", &named[..7], &tip[..7]);
    }
    let base = match (&options.base, named.as_str()) {
        (Some(_), "") => bail!("--base needs the commit too: --commit <commit>"),
        (None, "") => String::new(),
        (Some(rev), source) => {
            let base = commit(dir, rev).with_context(|| format!("--base {rev}: no such commit in this folder's repository"))?;
            let before = git(dir, &["merge-base", "--is-ancestor", &base, source]).ok().flatten().is_some();
            if !before || base == source {
                bail!("--base {rev}: not a commit before {}", &source[..7]);
            }
            base
        }
        // Where it left main; in main already: this one commit.
        (None, source) => {
            let main = crate::evidence::origin_main(dir).unwrap_or_default();
            let fork = line(dir, &["merge-base", &main, source]).filter(|fork| fork != source);
            fork.or_else(|| commit(dir, &format!("{source}^"))).unwrap_or_default()
        }
    };
    let mut depends = if named.is_empty() { vec![] } else { submodules(dir, &named) };
    for word in &options.depends {
        let Said { name, text: revision } = said("--depends", word, false)?;
        match depends.iter().find(|d| d.name == name) {
            Some(d) if d.revision.starts_with(&revision) => {}
            Some(d) => bail!("--depends {word}: the commit has {name} at {}", d.revision),
            None => depends.push(Dependency { name, revision }),
        }
    }
    let shots = super::shots::pictures(dir, &options.shots, &named)?;
    let delivery = Delivery {
        shots,
        source: named,
        base,
        depends,
        summary: text.trim().to_string(),
        ran: options.ran.iter().map(|w| said("--ran", w, false)).collect::<anyhow::Result<_>>()?,
        skipped: options.skipped.iter().map(|w| said("--skipped", w, true)).collect::<anyhow::Result<_>>()?,
        compatibility: options.compat.clone().unwrap_or_default(),
        risks: options.risks.clone(),
        focus: options.focus.clone(),
        ..Default::default()
    };
    let text = if options.any() { delivery.text() } else { text };
    Ok((text, Some(Box::new(delivery))))
}

fn short(hash: &str) -> String {
    hash.chars().take(7).collect()
}

/// What holds an agent's `etd task deliver` (Board #446): each required check
/// of the delivered commit that did not pass there, and that the agent does
/// not name with `--skipped` or `--ran` (the review shows those as its word).
/// Never held: the owner's own delivery, one without a commit, and a project
/// without `.etd/checks.json` on main. Rules or a repository that cannot be
/// read hold nothing either: that is said, and the review says the same.
pub(super) fn unmet(by: &Caller, dir: &Path, delivery: Option<&Delivery>) -> Vec<CheckResult> {
    let Some(delivery) = delivery.filter(|d| !d.source.is_empty() && matches!(by, Caller::Agent { .. })) else { return vec![] };
    let rows = match crate::evidence::unmet(dir, &delivery.source, &delivery.base) {
        Ok(rows) => rows.unwrap_or_default(),
        Err(why) => {
            eprintln!("the checks were not looked at before the delivery: {why}");
            return vec![];
        }
    };
    // `--skipped "ios-build: no Xcode here"` names ios-build too.
    let named =
        |check: &str| delivery.ran.iter().chain(&delivery.skipped).any(|s| s.name.split(':').next().unwrap_or_default().trim() == check);
    rows.into_iter().filter(|r| !named(&r.name)).collect()
}

/// Why nothing was delivered, and what to do: each check with its command.
pub(super) fn refusal(id: u32, unmet: &[CheckResult], source: &str) -> String {
    let mut lines = vec![format!(
        "nothing delivered: {} required check{} of .etd/checks.json did not pass on {}:",
        unmet.len(),
        if unmet.len() == 1 { "" } else { "s" },
        short(source)
    )];
    for r in unmet {
        let about = match (r.state, r.run.as_ref()) {
            (State::Failed, Some(run)) => format!(" (exit {}, {})", run.code, ago(run.at)),
            (State::Older, Some(run)) => format!(" ({}, not on this commit)", short(&run.commit)),
            (State::OtherCommand, Some(run)) => format!(" ({})", run.cmd),
            _ => String::new(),
        };
        lines.push(format!("  {:<18} {}{about}", r.name, r.state.word()));
        if !r.how.is_empty() {
            lines.push(format!("  {:<18} run: {}", "", r.how));
        }
    }
    let name = &unmet[0].name;
    lines.push(format!(
        "Run each on this exact state, commit exactly that and deliver #{id} again. One that cannot run here: \
         --skipped \"{name}=<why>\"; one that ran on another machine: --ran \"{name}=<where, result>\"."
    ));
    lines.join("\n")
}

/// The rows of `etd task changes`: the required (or usual) checks, then every
/// other run apart. What the agent says of one is marked as its word.
pub(super) fn print_results(results: &[CheckResult], tip: &str) {
    let row = |r: &CheckResult| {
        let run = r.run.as_ref();
        let by = run.map(|run| format!("{}, {} s, {}", run.by, run.secs, ago(run.at))).unwrap_or_default();
        let about = match (r.state, run) {
            (State::Older, Some(run)) => {
                let then = if run.code == 0 { "passed".to_string() } else { format!("exit {}", run.code) };
                format!(" ({then} on {}, {by})", short(&run.commit))
            }
            (State::Failed, Some(run)) => format!(" (exit {}, {by})", run.code),
            (State::OtherCommand, Some(run)) => format!(" ({}: exit {}, {by})", run.cmd, run.code),
            (_, Some(_)) => format!(" ({by})"),
            (_, None) => String::new(),
        };
        println!("  {:<24} {}{about}", r.name, r.state.word());
        if let (State::Failed | State::NotRun, Some(run)) = (r.state, run) {
            println!("      {}", run.tail.replace('\n', "\n      "));
        }
        if !r.files.is_empty() && r.state != State::Passed {
            let more = if r.more == 0 { String::new() } else { format!(" and {} more", r.more) };
            println!("      for {}{more}: {}", r.files.join(", "), r.how);
        }
        if !r.said.is_empty() {
            println!("      the agent says: {}", r.said);
        }
    };
    let of = |classes: &[Class]| results.iter().filter(|r| classes.contains(&r.class)).collect::<Vec<_>>();
    let (required, usual, extra) = (of(&[Class::Required]), of(&[Class::Usual]), of(&[Class::Extra, Class::Unknown]));
    for (title, rows) in [("Required checks", required), ("Checks this project usually runs", usual), ("Other runs", extra)] {
        if !rows.is_empty() {
            println!("\n{title} on {} ({})", short(tip), rows.len());
            rows.into_iter().for_each(row);
        }
    }
}

/// Where the work stands: only what there is evidence for.
pub(super) fn print_stages(stages: &Stages, tip: &str) {
    println!("\nWhere it stands");
    println!("  implemented  commit {}", short(tip));
    let verified = match stages.verified {
        Verified::Passed => "each required check passed on this commit".to_string(),
        Verified::Failed => "no: a required check failed on this commit".into(),
        Verified::Incomplete => "not complete: a required check has no result on this commit".into(),
        Verified::NothingRequired => "nothing is required for these files".into(),
        Verified::Unknown => format!("not known: {}", stages.why),
    };
    println!("  verified     {verified}");
    println!("  accepted     {}", stages.accepted.as_ref().map_or("no".into(), |a| format!("by you, {}", ago(a.at))));
    let main = short(&stages.main_tip);
    let merged = if stages.merged { "yes" } else { "no" };
    println!("  merged       {merged} (origin's main at {main}, as that machine last fetched it)");
    let released = match (stages.release.as_str(), stages.last_release.as_str()) {
        ("", "") => "no release tag is known there".to_string(),
        ("", last) => format!("no: not in {last}, the newest tag there"),
        (tag, _) => format!("tag {tag} has it (its packages, and where it runs, were not looked at)"),
    };
    println!("  released     {released}");
}

/// What the agent says, in `etd task changes`.
pub(super) fn print_delivery(delivery: &Delivery) {
    println!("\nThe agent says ({}, {})", delivery.by, ago(delivery.at));
    println!("  {}", delivery.text().replace('\n', "\n  "));
}

#[cfg(test)]
mod tests {
    use super::super::testing::git as run;
    use super::*;

    #[test]
    fn a_delivery_has_its_commit_and_where_the_work_started() {
        let dir = tempfile::tempdir().unwrap();
        let (origin, repo) = (dir.path().join("origin"), dir.path().join("app"));
        std::fs::create_dir(&origin).unwrap();
        run(&origin, &["init", "-q", "--bare", "-b", "main"]);
        run(dir.path(), &["clone", "-q", origin.to_str().unwrap(), repo.to_str().unwrap()]);
        let at = |rev: &str| commit(&repo, rev).unwrap();
        run(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        // A submodule, as the index has it.
        let vendor = "3f6c2a9e8d1b4f7a0c5e2d9b8a7f6e5d4c3b2a19";
        run(&repo, &["update-index", "--add", "--cacheinfo", &format!("160000,{vendor},Vendor/etd")]);
        run(&repo, &["commit", "-q", "-m", "two"]);
        run(&repo, &["push", "-q", "origin", "HEAD:main"]);
        run(&repo, &["fetch", "-q"]);
        run(&repo, &["switch", "-q", "-c", "task-1"]);
        for n in ["three", "four"] {
            run(&repo, &["commit", "-q", "--allow-empty", "-m", n]);
        }
        let options = |change: &dyn Fn(&mut Options)| {
            let mut options = Options::default();
            change(&mut options);
            options
        };
        let of = |text: &str, tip: &str, options: &Options| of(&repo, text.into(), tip, options);

        // Text only: nothing is made of the folder's HEAD.
        assert_eq!(of("done", "", &Options::default()).unwrap(), ("done".into(), None));
        // A branch: all of it, and the submodule. The text stays as typed.
        let (text, delivery) = of("Faster.", &at("task-1"), &Options::default()).unwrap();
        let delivery = delivery.unwrap();
        assert_eq!((text.as_str(), delivery.summary.as_str()), ("Faster.", "Faster."));
        assert_eq!((delivery.source.as_str(), delivery.base.as_str()), (at("task-1").as_str(), at("main").as_str()));
        let etd = Dependency { name: "Vendor/etd".into(), revision: vendor.into() };
        assert_eq!(delivery.depends, std::slice::from_ref(&etd));
        // On main: one commit, or from the one named.
        let on_main = |o: &mut Options| o.commit = Some("origin/main".into());
        let (_, delivery) = of("x", "", &options(&on_main)).unwrap();
        assert_eq!(delivery.unwrap().base, at("main^"));
        let from = options(&|o| (o.commit, o.base) = (Some("HEAD".into()), Some("main^".into())));
        assert_eq!(of("x", "", &from).unwrap().1.unwrap().base, at("main^"));

        // Everything named is in the text and in fields.
        let all = options(&|o| {
            o.depends = vec!["Vendor/etd=3f6c2a9".into(), "mm=0.2.2".into()];
            o.ran = vec!["macos-check=passed on mac-mini, a=b".into()];
            o.skipped = vec!["real Pi=needs a login".into(), "iPad".into()];
            o.compat = Some("No change.".into());
            (o.risks, o.focus) = (vec!["slow".into()], vec!["start.rs".into()]);
        });
        let (text, delivery) = of("Faster.", &at("task-1"), &all).unwrap();
        let delivery = delivery.unwrap();
        assert_eq!(text, delivery.text());
        assert_eq!(delivery.depends, [etd, Dependency { name: "mm".into(), revision: "0.2.2".into() }]);
        assert_eq!((delivery.ran[0].name.as_str(), delivery.ran[0].text.as_str()), ("macos-check", "passed on mac-mini, a=b"));
        assert_eq!((delivery.skipped[1].name.as_str(), delivery.skipped[1].text.as_str()), ("iPad", ""));

        // What cannot be right is said before anything is sent.
        let wrong = |tip: &str, change: &dyn Fn(&mut Options)| of("x", tip, &options(change)).unwrap_err().to_string();
        let tip = at("task-1");
        assert!(wrong("", &|o| o.commit = Some("nowhere".into())).contains("no such commit"));
        assert!(wrong(&tip, &|o| o.commit = Some("main".into())).contains("deliver the branch as it is"));
        assert!(wrong(&tip, &|o| o.base = Some("task-1".into())).contains("not a commit before"));
        assert!(wrong("", &|o| o.base = Some("main".into())).contains("--commit"));
        assert!(wrong(&tip, &|o| o.depends = vec!["Vendor/etd=1111111".into()]).contains("the commit has Vendor/etd at 3f6c2a9"));
        assert!(wrong(&tip, &|o| o.ran = vec!["rust-tests".into()]).contains("<name>=<text>"));
    }

    /// Board #446: an agent's delivery waits while a required check of its
    /// commit failed, is missing, or ran on another state; what it names with
    /// --skipped or --ran goes through, and the owner's never waits.
    #[test]
    fn a_delivery_waits_for_its_required_checks() {
        use et_proto::evidence::RULES_FILE;
        use et_proto::review::{Check, NOTES_REF};

        let dir = tempfile::tempdir().unwrap();
        let (origin, repo) = (dir.path().join("origin"), dir.path().join("app"));
        std::fs::create_dir(&origin).unwrap();
        run(&origin, &["init", "-q", "--bare", "-b", "main"]);
        run(dir.path(), &["clone", "-q", origin.to_str().unwrap(), repo.to_str().unwrap()]);
        let write = |file: &str, text: &str| {
            std::fs::create_dir_all(repo.join(file).parent().unwrap()).unwrap();
            std::fs::write(repo.join(file), text).unwrap();
        };
        let commit = |message: &str| {
            run(&repo, &["add", "-A"]);
            run(&repo, &["commit", "-q", "-m", message]);
            commit(&repo, "HEAD").unwrap()
        };
        write(
            RULES_FILE,
            r#"{"checks":[
            {"name":"tests","run":"scripts/check tests","cmd":"scripts/check --run tests","paths":["*.rs"]},
            {"name":"ios","run":"scripts/check ios","paths":["*.swift"]}]}"#,
        );
        commit("rules");
        run(&repo, &["push", "-q", "origin", "HEAD:main"]);
        run(&repo, &["fetch", "-q"]);
        run(&repo, &["switch", "-q", "-c", "task-1"]);
        write("a.rs", "fn a() {}\n");
        let tip = commit("a");
        // As `etd check` records it: a line of the note of the tree.
        let ran = |cmd: &str, code: i32| {
            let check = Check { name: "tests".into(), cmd: cmd.into(), code, at: 1, secs: 2, by: "mac/a".into(), tail: "boom".into() };
            let line = serde_json::to_string(&check).unwrap();
            run(&repo, &["notes", "--ref", NOTES_REF, "append", "-m", &line, "HEAD^{tree}"]);
        };
        let agent = Caller::Agent { session: "a".into(), claude_session: "c".into(), project: "app".into(), cwd: String::new() };
        let held = |by: &Caller, tip: &str, change: &dyn Fn(&mut Options)| {
            let mut options = Options::default();
            change(&mut options);
            let (_, delivery) = of(&repo, "x".into(), tip, &options).unwrap();
            unmet(by, &repo, delivery.as_deref()).into_iter().map(|r| (r.name, r.state)).collect::<Vec<_>>()
        };
        let as_is = |_: &mut Options| {};
        let missing = vec![("tests".to_string(), State::Missing)];

        // Missing: held, with the command; ios is not needed for a.rs.
        assert_eq!(held(&agent, &tip, &as_is), missing);
        let (_, delivery) = of(&repo, "x".into(), &tip, &Options::default()).unwrap();
        let said = refusal(1, &unmet(&agent, &repo, delivery.as_deref()), &tip);
        assert!(said.starts_with("nothing delivered: 1 required check of .etd/checks.json did not pass on "), "{said}");
        assert!(said.contains("tests              missing\n                     run: scripts/check tests"), "{said}");
        assert!(said.contains("--skipped \"tests=<why>\""), "{said}");
        // In a folder of the checkout, too (Board #478).
        std::fs::create_dir_all(repo.join("crates/a")).unwrap();
        let rows = unmet(&agent, &repo.join("crates/a"), delivery.as_deref());
        assert_eq!(rows.into_iter().map(|r| (r.name, r.state)).collect::<Vec<_>>(), missing);
        // The owner's own delivery, and one with no commit, never wait.
        assert_eq!(held(&Caller::You { project: "app".into() }, &tip, &as_is), []);
        assert_eq!(held(&agent, "", &as_is), []);

        // Only a part of it (another command): held. Failed: held.
        ran("scripts/check --run tests --filter a", 0);
        assert_eq!(held(&agent, &tip, &as_is), [("tests".to_string(), State::OtherCommand)]);
        ran("scripts/check --run tests", 101);
        assert_eq!(held(&agent, &tip, &as_is), [("tests".to_string(), State::Failed)]);
        // What the agent names goes through, as its word in the review.
        assert_eq!(held(&agent, &tip, &|o| o.skipped = vec!["tests=no time".into()]), []);
        assert_eq!(held(&agent, &tip, &|o| o.skipped = vec!["tests: this machine has no Rust".into()]), []);
        assert_eq!(held(&agent, &tip, &|o| o.ran = vec!["tests=passed on mac-mini".into()]), []);
        assert_eq!(held(&agent, &tip, &|o| o.skipped = vec!["ios=no Xcode".into()]).len(), 1, "another check");
        // Passed on this exact tree, after the failure: delivered.
        ran("scripts/check --run tests", 0);
        assert_eq!(held(&agent, &tip, &as_is), []);

        // An edit after the check: the new commit has no run of its own.
        write("a.rs", "fn a() { b() }\n");
        let edited = commit("b");
        let rows = held(&agent, &edited, &as_is);
        assert_eq!(rows, [("tests".to_string(), State::Older)]);
        // Uncommitted, it is not delivered: the branch's tip is.
        write("a.rs", "fn a() {}\n");
        assert_eq!(held(&agent, &edited, &as_is), rows);
        // On main, with no branch: the commit named, by the rules of where it started.
        run(&repo, &["push", "-q", "origin", "HEAD:main"]);
        run(&repo, &["fetch", "-q"]);
        assert_eq!(held(&agent, "", &|o| o.commit = Some(edited.clone())), [("tests".to_string(), State::Missing)]);
        assert_eq!(held(&agent, "", &|o| (o.commit, o.base) = (Some(edited.clone()), Some("origin/main~2".into()))), rows);
    }
}
