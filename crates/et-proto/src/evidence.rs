//! What a delivery says, and what etd finds (Board #405). The two stay apart:
//!
//! - `Delivery` is the agent's word: the commit, what it depends on, what it
//!   left out, the risks. A check named there is a claim, never a result.
//! - `CheckResult` and `Stages` are what etd finds in the checkout and on the
//!   Board when it is asked (op `changes`). Each stage is looked up on its
//!   own: none follows from another, and none says that a machine runs it.
//!
//! Which checks a change needs is the project's own list (`Rules`,
//! `RULES_FILE` on origin's main), by the files it changes: not every name
//! that was ever recorded.
use serde::{Deserialize, Serialize};

use crate::board::{tip_ok, MAX_TEXT};
use crate::review::{first, CheckRun, MAX_CMD};

/// The project's list of checks, read from origin's main (never from the
/// branch under review, which could take a check out).
pub const RULES_FILE: &str = ".etd/checks.json";

/// `CheckResult::files`: the most; `more` counts the rest.
pub const MAX_FILES: usize = 5;

/// A delivery's pictures (Board #449): the most, and the largest one as the
/// Board keeps it. etd shrinks a larger one first.
pub const MAX_SHOTS: usize = 6;
pub const MAX_SHOT_BYTES: u64 = 1024 * 1024;
/// A picture's caption, in characters.
pub const MAX_CAPTION: usize = 200;
/// The Board deletes a closed task's pictures this long after it closed.
pub const SHOTS_KEPT: u64 = 14 * 24 * 3600;

/// What an agent says of its work, with `deliver` or `done`. All of it is
/// its word; the Board fills `by`, `at` and `machine` itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Delivery {
    /// Who delivered it, when, and the machine whose `~/<project>` has
    /// `source`. What a request says here does not count.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub by: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub at: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub machine: String,
    /// The commit delivered, a full hash; empty: no commit was named.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source: String,
    /// The commit that the work started from: `base..source` is the work,
    /// also once main has it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub base: String,
    /// Other revisions it builds on: the submodules of `source`, and what the
    /// agent named.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub depends: Vec<Dependency>,
    /// What changed.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub summary: String,
    /// Checks that it says ran, such as one on another machine, whose record
    /// stays there: a claim.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ran: Vec<Said>,
    /// What was skipped or not verified, and why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<Said>,
    /// Older peers, apps and data.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub compatibility: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub risks: Vec<String>,
    /// What the reviewer should look at first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub focus: Vec<String>,
    /// Pictures of the work, such as a UI change before and after (Board
    /// #449). The Board keeps their bytes in files of its own.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shots: Vec<Shot>,
}

/// A picture of the work (Board #449): etd copies it to the Board's machine
/// with the delivery, so the review has it after the checkout is reused or
/// while the agent's machine sleeps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shot {
    /// The file's name as the agent made it (`after.png`).
    pub name: String,
    /// What it shows, in the agent's words: the device, light or dark.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub caption: String,
    /// The commit checked out when it was made: the newest of the delivered
    /// commit's history that is older than the file. Empty: not known.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub commit: String,
    /// When it was made: the file's time.
    #[serde(skip_serializing_if = "is_zero")]
    pub at: u64,
    /// `png` or `jpeg`.
    pub kind: String,
    /// SHA-256 of the bytes, hex: the Board's file, and the app's cache.
    pub hash: String,
    pub bytes: u64,
    /// In pixels; 0: not known.
    #[serde(skip_serializing_if = "is_zero32")]
    pub width: u32,
    #[serde(skip_serializing_if = "is_zero32")]
    pub height: u32,
    /// The bytes in base64, only on the way to the Board's etd, which keeps
    /// them in a file: never in the record.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub data: String,
}

fn is_zero32(n: &u32) -> bool {
    *n == 0
}

impl Shot {
    /// `after.png (iPhone 17 Pro, dark)`.
    pub fn line(&self) -> String {
        match self.caption.is_empty() {
            true => self.name.clone(),
            false => format!("{} ({})", self.name, self.caption),
        }
    }

    /// The file extension the Board keeps it with.
    pub fn extension(&self) -> &'static str {
        match self.kind.as_str() {
            "jpeg" => "jpg",
            _ => "png",
        }
    }

    /// What goes into the record: all but the bytes.
    pub fn kept(&self) -> Shot {
        Shot { data: String::new(), ..self.clone() }
    }

    fn check(&self) -> Result<(), String> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 255 || name.contains(char::is_control) {
            return Err("a picture's name is one line of at most 255 characters".into());
        }
        if self.caption.chars().count() > MAX_CAPTION || self.caption.contains(char::is_control) {
            return Err(format!("{name}: a caption is one line of at most {MAX_CAPTION} characters"));
        }
        if !matches!(self.kind.as_str(), "png" | "jpeg") {
            return Err(format!("{name}: a picture is a PNG or a JPEG"));
        }
        if !hash_ok(&self.hash) {
            return Err(format!("{name}: not a SHA-256 hash: {}", self.hash.chars().take(80).collect::<String>()));
        }
        if self.bytes == 0 || self.bytes > MAX_SHOT_BYTES {
            return Err(format!("{name}: a picture has 1 byte to {} MB", MAX_SHOT_BYTES / (1024 * 1024)));
        }
        tip_ok(&self.commit)
    }
}

/// 64 lowercase hex digits: a picture's file name on the Board's machine.
pub fn hash_ok(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Dependency {
    pub name: String,
    pub revision: String,
}

/// A thing, and what the agent says of it (may be empty).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Said {
    pub name: String,
    pub text: String,
}

impl Said {
    fn line(&self) -> String {
        match self.text.is_empty() {
            true => self.name.clone(),
            false => format!("{}: {}", self.name, self.text),
        }
    }
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Delivery {
    /// The agent named more than the commit: `text` says more than its summary.
    pub fn says_more(&self) -> bool {
        let Delivery { ran, skipped, compatibility, risks, focus, shots, .. } = self;
        !(ran.is_empty() && skipped.is_empty() && compatibility.is_empty() && risks.is_empty() && focus.is_empty() && shots.is_empty())
    }

    /// All of it as text: what an app or a Board that does not know the
    /// fields shows, and what the owner reads before Confirm.
    pub fn text(&self) -> String {
        let mut lines: Vec<String> = vec![];
        let mut line = |label: &str, text: &str| {
            if !text.is_empty() {
                lines.push(if label.is_empty() { text.to_string() } else { format!("{label}: {text}") });
            }
        };
        line("", self.summary.trim());
        let from = if self.base.is_empty() { String::new() } else { format!(" (from {})", short(&self.base)) };
        if !self.source.is_empty() {
            line("Commit", &format!("{}{from}", short(&self.source)));
        }
        let depends: Vec<String> = self.depends.iter().map(|d| format!("{} {}", d.name, short(&d.revision))).collect();
        line("Depends on", &depends.join(", "));
        self.ran.iter().for_each(|s| line("Says it ran", &s.line()));
        self.skipped.iter().for_each(|s| line("Skipped", &s.line()));
        line("Compatibility", self.compatibility.trim());
        self.risks.iter().for_each(|r| line("Risk", r));
        self.focus.iter().for_each(|f| line("Look at", f));
        self.shots.iter().for_each(|s| line("Picture", &s.line()));
        lines.join("\n")
    }

    /// Its limits: it is kept with the task.
    pub(crate) fn check(&self) -> Result<(), String> {
        tip_ok(&self.source)?;
        tip_ok(&self.base)?;
        let names = self.depends.iter().map(|d| &d.name).chain(self.ran.iter().chain(&self.skipped).map(|s| &s.name));
        if names.chain(&self.risks).chain(&self.focus).any(|n| n.trim().is_empty()) {
            return Err("the delivery has an entry without a name or text".into());
        }
        if self.text().chars().count() > MAX_TEXT {
            return Err(format!("the delivery is longer than {MAX_TEXT} characters"));
        }
        if self.shots.len() > MAX_SHOTS {
            return Err(format!("a delivery has at most {MAX_SHOTS} pictures"));
        }
        self.shots.iter().try_for_each(Shot::check)
    }

    /// What the record keeps: the pictures without their bytes.
    pub fn kept(self) -> Delivery {
        Delivery { shots: self.shots.iter().map(Shot::kept).collect(), ..self }
    }
}

/// The start of a hash; a revision that is none (a version) stays whole.
fn short(revision: &str) -> &str {
    match revision.len() >= 40 && revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        true => &revision[..7],
        false => revision,
    }
}

/// The owner accepted a delivery (the change `accept`, not a `done`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Accepted {
    pub at: u64,
    /// The commit accepted; empty: not known (an older app, a text delivery).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tip: String,
}

/// `RULES_FILE`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Rules {
    pub checks: Vec<Rule>,
    /// The tags that are releases (`*` is any characters); none: `v*`.
    pub releases: Vec<String>,
}

/// A named check, and the changes that need it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Rule {
    pub name: String,
    /// How to run it.
    pub run: String,
    /// The command line that `etd check` records for the whole check. A run
    /// of another command under this name does not count. Empty: any.
    pub cmd: String,
    /// A changed file with one of these paths needs it. `*` is any
    /// characters, `/` too.
    pub paths: Vec<String>,
    /// So does one of `code.paths` whose text has one of `code.words`,
    /// before or after the change.
    pub code: Code,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Code {
    pub paths: Vec<String>,
    pub words: Vec<String>,
}

impl Rules {
    pub fn read(json: &str) -> Result<Rules, String> {
        let mut rules: Rules = serde_json::from_str(json).map_err(|e| format!("{RULES_FILE}: {e}"))?;
        if rules.checks.iter().any(|r| r.name.trim().is_empty()) {
            return Err(format!("{RULES_FILE}: a check without a name"));
        }
        if rules.releases.is_empty() {
            rules.releases.push("v*".into());
        }
        Ok(rules)
    }

    /// Each check of the project, with the files of `changed` that need it.
    /// `has(rule, file)`: the file's text has one of that rule's words.
    pub fn needs(&self, changed: &[String], has: impl Fn(&Rule, &str) -> bool) -> Vec<Need> {
        let need = |rule: &Rule| {
            let any = |patterns: &[String], file: &str| patterns.iter().any(|p| matches(p, file));
            let needs = |file: &&String| any(&rule.paths, file) || (any(&rule.code.paths, file) && has(rule, file));
            let mut files: Vec<String> = changed.iter().filter(needs).cloned().collect();
            let more = files.len().saturating_sub(MAX_FILES);
            files.truncate(MAX_FILES);
            Need { name: rule.name.clone(), run: rule.run.clone(), cmd: rule.cmd.clone(), files, more }
        };
        self.checks.iter().map(need).collect()
    }
}

/// `path` is what `pattern` says: `*` is any characters, `/` too, as in the
/// `case` of a shell (scripts/affected.sh reads the same file).
pub fn matches(pattern: &str, path: &str) -> bool {
    let mut parts = pattern.split('*');
    let start = parts.next().unwrap_or_default();
    let Some(mut rest) = path.strip_prefix(start) else { return false };
    let mut parts: Vec<&str> = parts.collect();
    let Some(end) = parts.pop() else { return rest.is_empty() };
    for part in parts {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(end)
}

/// A check of the project, and the changed files that need it: none, and it
/// is not required.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Need {
    pub name: String,
    pub run: String,
    pub cmd: String,
    /// At most `MAX_FILES`.
    pub files: Vec<String>,
    /// How many files more.
    pub more: usize,
}

/// What `etd check --evidence` finds in a checkout: one line of JSON for the
/// script of op `changes`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Found {
    /// The project's checks; None: `why` says why they are not known.
    pub needs: Option<Vec<Need>>,
    pub why: String,
    /// `Stages::release` and `Stages::last_release`.
    pub release: String,
    pub last_release: String,
    /// What ran on the same work before a rebase that brought only others'
    /// commits, none of which changes a file of it (Board #474), each on the
    /// commit it had then. For `results` it is of an earlier commit.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<CheckRun>,
}

/// How a check stands on one commit: a row of the review.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckResult {
    pub name: String,
    pub class: Class,
    pub state: State,
    /// The run that `state` is about: on the commit's exact tree, but for
    /// `older`. None: `missing`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<CheckRun>,
    /// Required: how to run it, and the changed files that need it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub how: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "none_more")]
    pub more: usize,
    /// What the agent says of it (`Delivery::ran`). It changes no `state`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub said: String,
}

fn none_more(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// The project's rules want it for these files.
    Required,
    /// The project has no rules: one that main's last commits have.
    Usual,
    /// Any other run: a focused one, a diagnostic.
    Extra,
    /// Of a newer etd.
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The last run on this exact tree, of the whole check.
    Passed,
    Failed,
    /// Exit 3 of a named check: a program was missing.
    NotRun,
    /// Exit 4 of a named check: the checkout changed meanwhile.
    Changed,
    /// Only another command ran under this name.
    OtherCommand,
    /// No run on this tree, but one on an earlier commit, or on the same
    /// work before a rebase (`run`).
    Older,
    /// No run.
    Missing,
    /// Of a newer etd.
    #[default]
    #[serde(other)]
    Unknown,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            State::Passed => "passed",
            State::Failed => "failed",
            State::NotRun => "did not run",
            State::Changed => "no result: the checkout changed while it ran",
            State::OtherCommand => "another command ran under this name",
            State::Older => "only on an earlier commit",
            State::Missing => "missing",
            State::Unknown => "unknown",
        }
    }
}

/// `<name> (focused)`: a part of the check `<name>`, always extra.
const FOCUSED: &str = " (focused)";

/// The rows of commit `tip`: the required checks (`needs` that have files),
/// then the usual ones when the project's rules are not known, then every
/// other run. `runs`: of the newest commit first, and on a commit the oldest
/// first, as the notes have them.
pub fn results(needs: Option<&[Need]>, usual: &[String], runs: &[CheckRun], said: &[Said], tip: &str) -> Vec<CheckResult> {
    let row = |name: &str, class: Class, need: Option<&Need>| {
        let of_name = || runs.iter().filter(|r| r.name == name);
        let whole = |r: &&CheckRun| need.is_none_or(|n| n.cmd.is_empty() || r.cmd == first(&n.cmd, MAX_CMD));
        let known = needs.unwrap_or_default().iter().any(|n| n.name == name.strip_suffix(FOCUSED).unwrap_or(name));
        let earlier = || {
            let commit = &of_name().find(|r| whole(r))?.commit;
            of_name().filter(whole).rfind(|r| r.commit == *commit)
        };
        let (state, run) = if let Some(run) = of_name().filter(whole).rfind(|r| r.commit == tip) {
            let state = match run.code {
                0 => State::Passed,
                3 if known => State::NotRun,
                4 if known => State::Changed,
                _ => State::Failed,
            };
            (state, Some(run))
        } else if let Some(run) = of_name().rfind(|r| r.commit == tip) {
            (State::OtherCommand, Some(run))
        } else if let Some(run) = earlier() {
            (State::Older, Some(run))
        } else {
            (State::Missing, None)
        };
        let said: Vec<&str> = said.iter().filter(|s| s.name == name).map(|s| s.text.as_str()).collect();
        CheckResult {
            name: name.to_string(),
            class,
            state,
            run: run.cloned(),
            how: need.map(|n| n.run.clone()).unwrap_or_default(),
            files: need.map(|n| n.files.clone()).unwrap_or_default(),
            more: need.map_or(0, |n| n.more),
            said: said.join("; "),
        }
    };
    let required = needs.unwrap_or_default().iter().filter(|n| !n.files.is_empty());
    let mut rows: Vec<CheckResult> = required.map(|n| row(&n.name, Class::Required, Some(n))).collect();
    let usual = if needs.is_none() { usual } else { &[] };
    let more = usual.iter().map(|n| (n, Class::Usual)).chain(runs.iter().map(|r| (&r.name, Class::Extra)));
    for (name, class) in more {
        if !rows.iter().any(|r| r.name == *name) {
            rows.push(row(name, class, None));
        }
    }
    rows
}

/// What there is evidence for, each looked up on its own. That there is a
/// commit is `Changes::tip`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stages {
    /// The required checks on this commit's exact tree, on that machine.
    pub verified: Verified,
    /// Why `verified` is `unknown`.
    pub why: String,
    /// The owner's Accept. None: not accepted; `done` alone is none.
    pub accepted: Option<Accepted>,
    /// Origin's main has the commit, as that checkout knows origin
    /// (`main_tip`): nothing was fetched. A commit that was rebased on its
    /// way there is another one, and this is false.
    pub merged: bool,
    pub main_tip: String,
    /// The first release tag that has the commit; empty: no tag there has
    /// it. A tag says no more: not that its packages were built, nor that a
    /// machine or a phone runs it.
    pub release: String,
    /// The newest release tag there; empty: the project has none, or that
    /// machine's etd is older and did not look.
    pub last_release: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verified {
    /// Each required check passed.
    Passed,
    /// One failed.
    Failed,
    /// None failed, and one has no result on this commit.
    Incomplete,
    /// The project's rules want none for these files.
    NothingRequired,
    /// What is required is not known (`why`).
    #[default]
    #[serde(other)]
    Unknown,
}

impl Verified {
    /// From the rows of `results`; `known`: the project's rules were read.
    pub fn of(results: &[CheckResult], known: bool) -> Verified {
        let mut required = results.iter().filter(|r| r.class == Class::Required).map(|r| r.state).peekable();
        if !known {
            Verified::Unknown
        } else if required.peek().is_none() {
            Verified::NothingRequired
        } else {
            required.fold(Verified::Passed, |so_far, state| match (so_far, state) {
                (Verified::Failed, _) | (_, State::Failed) => Verified::Failed,
                (so_far, State::Passed) => so_far,
                _ => Verified::Incomplete,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(commit: &str, name: &str, cmd: &str, code: i32, at: u64) -> CheckRun {
        CheckRun { commit: commit.into(), name: name.into(), cmd: cmd.into(), code, at, ..Default::default() }
    }

    fn need(name: &str, files: &[&str]) -> Need {
        let (run, cmd) = (format!("check.sh {name}"), format!("check.sh --run {name}"));
        Need { name: name.into(), run, cmd, files: files.iter().map(|f| f.to_string()).collect(), more: 0 }
    }

    fn states(rows: &[CheckResult]) -> Vec<(&str, Class, State)> {
        rows.iter().map(|r| (r.name.as_str(), r.class, r.state)).collect()
    }

    #[test]
    fn a_star_is_any_characters() {
        for (pattern, path) in [("*.rs", "crates/a/src/x.rs"), ("crates/*", "crates/a/b"), ("a", "a"), ("*", ""), ("a*b*c", "a/b/b/c")] {
            assert!(matches(pattern, path), "{pattern} {path}");
        }
        for (pattern, path) in [("*.rs", "a.rs.txt"), ("crates/*", "xcrates/a"), ("a", "ab"), ("a*a", "a"), ("a*b*c", "a/c/b")] {
            assert!(!matches(pattern, path), "{pattern} {path}");
        }
    }

    #[test]
    fn a_check_is_needed_by_path_or_by_the_words_in_the_code() {
        let rules = Rules::read(
            r#"{"about":"x","checks":[
                {"name":"tests","run":"t","cmd":"t --run","paths":["*.rs","Cargo.*"]},
                {"name":"mac","paths":["apple/*"],"code":{"paths":["*.rs"],"words":["target_os"]}},
                {"name":"nix","paths":["flake.nix"]}]}"#,
        )
        .unwrap();
        assert_eq!(rules.releases, ["v*"]);
        let changed: Vec<String> = (0..7).map(|n| format!("src/{n}.rs")).chain(["README.md".into()]).collect();
        let needs = rules.needs(&changed, |rule, file| rule.code.words == ["target_os"] && file == "src/3.rs");
        let of: Vec<(&str, usize, usize)> = needs.iter().map(|n| (n.name.as_str(), n.files.len(), n.more)).collect();
        assert_eq!(of, [("tests", MAX_FILES, 2), ("mac", 1, 0), ("nix", 0, 0)]);
        assert_eq!(needs[1].files, ["src/3.rs"]);
        assert!(Rules::read("{").is_err());
        assert!(Rules::read(r#"{"checks":[{"paths":["*"]}]}"#).is_err(), "a check without a name");
    }

    /// What ran on the exact tree, what ran before, and what never ran are
    /// three things; so are a check that failed and one that could not run.
    #[test]
    fn each_required_check_says_how_it_stands_on_this_commit() {
        let whole = |commit: &str, name: &str, code, at| run(commit, name, &format!("check.sh --run {name}"), code, at);
        let runs = [
            whole("tip", "passed", 1, 1),
            whole("tip", "passed", 0, 2), // the last run counts
            whole("tip", "failed", 0, 1),
            whole("tip", "failed", 101, 2),
            whole("tip", "no-tools", 3, 1),
            whole("tip", "moved", 4, 1),
            run("tip", "by-hand", "true", 0, 1),
            // By hand after the real one: the real one counts.
            whole("tip", "both", 1, 1),
            run("tip", "both", "true", 0, 2),
            whole("mid", "earlier", 1, 1),
            whole("mid", "earlier", 0, 2),
            whole("old", "earlier", 1, 3),
            run("tip", "passed (focused)", "check.sh --run passed -p a", 3, 1),
            run("tip", "ls", "ls", 3, 1),
        ];
        let names = ["passed", "failed", "no-tools", "moved", "by-hand", "both", "earlier", "never"];
        let mut needs: Vec<Need> = names.iter().map(|n| need(n, &["a.rs"])).collect();
        needs.push(need("nix", &[]));
        let said = [Said { name: "never".into(), text: "passed on the Mac".into() }];
        let rows = results(Some(&needs), &["old name".into()], &runs, &said, "tip");
        use Class::{Extra, Required};
        assert_eq!(
            states(&rows),
            [
                ("passed", Required, State::Passed),
                ("failed", Required, State::Failed),
                ("no-tools", Required, State::NotRun),
                ("moved", Required, State::Changed),
                ("by-hand", Required, State::OtherCommand),
                ("both", Required, State::Failed),
                ("earlier", Required, State::Older),
                ("never", Required, State::Missing),
                // A diagnostic's exit 3 is its own; a part of a named check has the check's codes.
                ("passed (focused)", Extra, State::NotRun),
                ("ls", Extra, State::Failed),
            ],
            "no name from main's history, and none that these files do not need"
        );
        let earlier = rows[6].run.as_ref().unwrap();
        assert_eq!((earlier.commit.as_str(), earlier.code, earlier.at), ("mid", 0, 2), "the last run on the newest commit that has one");
        assert_eq!((rows[7].said.as_str(), rows[7].run.is_none()), ("passed on the Mac", true), "a claim is no result");
        assert_eq!((rows[0].how.as_str(), rows[0].files.len()), ("check.sh passed", 1));

        let of = |names: &[&str]| {
            let rows: Vec<CheckResult> = rows.iter().filter(|r| names.contains(&r.name.as_str())).cloned().collect();
            Verified::of(&rows, true)
        };
        assert_eq!(of(&["passed", "ls"]), Verified::Passed, "an extra run that failed is extra");
        assert_eq!(of(&["passed", "never"]), Verified::Incomplete, "whatever the agent says of it");
        for name in ["no-tools", "moved", "by-hand", "earlier"] {
            assert_eq!(of(&["passed", name]), Verified::Incomplete, "{name}");
        }
        assert_eq!(of(&["never", "failed", "passed"]), Verified::Failed);
        assert_eq!(of(&["ls"]), Verified::NothingRequired);
        assert_eq!(Verified::of(&rows, false), Verified::Unknown);
    }

    #[test]
    fn without_rules_the_usual_names_are_no_requirement() {
        let runs = [run("tip", "cargo test", "cargo test", 0, 1), run("tip", "x", "x", 3, 1)];
        let rows = results(None, &["cargo test".into(), "cargo clippy".into()], &runs, &[], "tip");
        assert_eq!(
            states(&rows),
            [
                ("cargo test", Class::Usual, State::Passed),
                ("cargo clippy", Class::Usual, State::Missing),
                ("x", Class::Extra, State::Failed)
            ]
        );
    }

    #[test]
    fn a_delivery_reads_as_text_too_and_has_limits() {
        let hash = "3f6c2a9e8d1b4f7a0c5e2d9b8a7f6e5d4c3b2a19";
        let said = |name: &str, text: &str| Said { name: name.into(), text: text.into() };
        let delivery = Delivery {
            source: hash.into(),
            base: "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d".into(),
            depends: vec![
                Dependency { name: "Vendor/etd".into(), revision: hash.into() },
                Dependency { name: "mm".into(), revision: "0.2.2".into() },
            ],
            summary: "Faster start.\n".into(),
            ran: vec![said("macos-check", "passed on mac-mini")],
            skipped: vec![said("real Pi", "")],
            compatibility: "No change.".into(),
            risks: vec!["The timeout is short.".into()],
            focus: vec!["start.rs".into()],
            ..Default::default()
        };
        let text = "Faster start.\nCommit: 3f6c2a9 (from 1a2b3c4)\nDepends on: Vendor/etd 3f6c2a9, mm 0.2.2\n\
                    Says it ran: macos-check: passed on mac-mini\nSkipped: real Pi\nCompatibility: No change.\n\
                    Risk: The timeout is short.\nLook at: start.rs";
        assert_eq!(delivery.text(), text);
        assert!(delivery.says_more() && delivery.check().is_ok());
        let plain = Delivery { source: hash.into(), summary: "x".into(), ..Default::default() };
        assert!(!plain.says_more());
        let refused = |change: &dyn Fn(&mut Delivery)| {
            let mut wrong = delivery.clone();
            change(&mut wrong);
            wrong.check().is_err()
        };
        assert!(refused(&|d| d.source = "HEAD; rm -rf ~".into()));
        assert!(refused(&|d| d.base = "main".into()));
        assert!(refused(&|d| d.skipped.push(said(" ", "why"))));
        assert!(refused(&|d| d.risks.push(String::new())));
        assert!(refused(&|d| d.focus.push("x".repeat(MAX_TEXT))));
    }

    /// A word of a newer etd does not break the answer for this one.
    #[test]
    fn a_state_of_a_newer_etd_is_unknown() {
        let row: CheckResult = serde_json::from_str(r#"{"name":"a","class":"optional","state":"cached","new":1}"#).unwrap();
        assert_eq!((row.class, row.state), (Class::Unknown, State::Unknown));
        let stages: Stages = serde_json::from_str(r#"{"verified":"by_ci"}"#).unwrap();
        assert_eq!((stages.verified, stages.merged), (Verified::Unknown, false));
    }
}
