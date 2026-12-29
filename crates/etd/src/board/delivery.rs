//! `etd task deliver` and `etd task done` with what the delivery says in
//! fields (Board #405, et-proto `evidence`): the commit and where its work
//! started, from this folder's repository, and what the agent names. The text
//! has all of it too, for an app or a Board that does not know the fields.
use std::path::Path;

use anyhow::{bail, Context};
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
}

impl Options {
    pub(super) fn any(&self) -> bool {
        let Options { commit, base, depends, ran, skipped, compat, risks, focus } = self;
        commit.is_some() || base.is_some() || compat.is_some() || [depends, ran, skipped, risks, focus].iter().any(|o| !o.is_empty())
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
    let delivery = Delivery {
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
}
