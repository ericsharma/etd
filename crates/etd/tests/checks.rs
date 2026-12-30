//! `scripts/check.sh`, the named checks, with the real `etd check`, in a
//! small repository of its own: the names it records and on which tree, its
//! exit codes, and that a focused run is never its suite. cargo, rustc and
//! the tests' programs are stand-ins that say how they were called.
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use et_proto::evidence::{Rules, RULES_FILE};
use et_proto::review::{Check, NOTES_REF};

const SUITES: [&str; 7] = ["rust-format", "rust-clippy", "rust-tests", "protocol-contract", "live-integration", "macos-check", "ios-check"];

/// What the scripts call, besides the stand-ins.
const PROGRAMS: [&str; 20] = [
    "bash", "sh", "env", "git", "sed", "grep", "sort", "head", "tail", "cut", "tr", "wc", "cat", "cp", "rm", "rmdir", "mktemp", "dirname",
    "uname", "touch",
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

/// A repository with this one's scripts, and a PATH of its own.
struct Repo {
    dir: tempfile::TempDir,
}

impl Repo {
    fn new() -> Self {
        let repo = Repo { dir: tempfile::tempdir().unwrap() };
        for folder in ["repo/scripts", "repo/.github/workflows", "repo/crates/etd/tests", "bin", "home", "tmp"] {
            std::fs::create_dir_all(repo.dir.path().join(folder)).unwrap();
        }
        // What the scripts read: Rust's version, mm's commit, node's version.
        for file in
            ["scripts/check.sh", "scripts/test.sh", "scripts/check-test-tools.sh", ".github/workflows/ci.yml", "crates/etd/Cargo.toml"]
        {
            std::fs::copy(root().join(file), repo.path().join(file)).unwrap();
        }
        repo.write("crates/etd/tests/a.rs", "// tools::node(22, 18)\n");
        repo.write("a.txt", "a\n");
        for program in PROGRAMS {
            let path = std::env::var_os("PATH").unwrap();
            let found = std::env::split_paths(&path).map(|d| d.join(program)).find(|p| p.is_file());
            symlink(found.unwrap_or_else(|| panic!("no {program} on PATH")), repo.bin(program)).unwrap();
        }
        symlink(env!("CARGO_BIN_EXE_etd"), repo.bin("etd")).unwrap();
        // The versions that this repository asks for.
        let rust = between(&std::fs::read_to_string(root().join(".github/workflows/ci.yml")).unwrap(), "RUSTUP_TOOLCHAIN: \"", "\"");
        let mm = between(&std::fs::read_to_string(root().join("crates/etd/Cargo.toml")).unwrap(), "rev = \"", "\"");
        repo.program("rustc", &format!("echo 'rustc {rust} (abc 2026-01-01)'"));
        repo.program("node", "echo v22.18.0");
        repo.program("tmux", "echo tmux 3.8");
        repo.program("mm", &format!("echo 'mm 0.2.2 ({})'", &mm[..8]));
        repo.cargo("true");
        repo.git(&["init", "-q"]);
        repo.commit("one");
        repo
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    fn bin(&self, program: &str) -> PathBuf {
        self.dir.path().join("bin").join(program)
    }

    fn write(&self, file: &str, text: &str) {
        std::fs::write(self.path().join(file), text).unwrap();
    }

    fn program(&self, name: &str, does: &str) {
        let _ = std::fs::remove_file(self.bin(name));
        std::fs::write(self.bin(name), format!("#!/bin/sh\n{does}\n")).unwrap();
        std::fs::set_permissions(self.bin(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A cargo that says its arguments, and whether a skipped test fails;
    /// then it `does`. `cargo fmt --version` and the like only answer.
    fn cargo(&self, does: &str) {
        self.program(
            "cargo",
            &format!("case \"$*\" in *--version) exit 0 ;; esac\necho \"cargo $*, required=$ETD_REQUIRE_TOOLS\"\n{does}"),
        );
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(self.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }

    /// `scripts/check.sh <args>`, from a folder below the root: exit code, output.
    fn check(&self, args: &[&str]) -> (i32, String) {
        let Output { status, stdout, stderr } = Command::new("../scripts/check.sh")
            .args(args)
            .current_dir(self.path().join("crates"))
            .env_clear()
            .env("PATH", self.dir.path().join("bin"))
            .env("HOME", self.dir.path().join("home"))
            .env("ETD_HOME", self.dir.path().join("home"))
            .env("TMPDIR", self.dir.path().join("tmp"))
            .output()
            .unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&stdout), String::from_utf8_lossy(&stderr));
        (status.code().unwrap_or_else(|| panic!("no exit code: {said}")), said)
    }

    /// The checks of the last commit: name and exit code, in order.
    fn recorded(&self) -> Vec<(String, i32)> {
        self.notes().into_iter().map(|c| (c.name, c.code)).collect()
    }

    fn notes(&self) -> Vec<Check> {
        let tree = self.git(&["rev-parse", "HEAD^{tree}"]);
        let out = Command::new("git").arg("-C").arg(self.path()).args(["notes", "--ref", NOTES_REF, "show", &tree]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }
}

fn between(text: &str, start: &str, end: &str) -> String {
    let rest = &text[text.find(start).unwrap() + start.len()..];
    rest[..rest.find(end).unwrap()].to_string()
}

fn pairs(of: &[(&str, i32)]) -> Vec<(String, i32)> {
    of.iter().map(|(name, code)| (name.to_string(), *code)).collect()
}

#[test]
fn a_suite_has_one_name_each_time_on_the_tree_that_is_committed() {
    let repo = Repo::new();
    // A change, a new file and a staged one, not committed yet.
    repo.write("a.txt", "changed\n");
    repo.write("new.txt", "new\n");
    repo.write("staged.txt", "staged\n");
    repo.git(&["add", "staged.txt"]);
    let index = std::fs::read(repo.path().join(".git/index")).unwrap();
    for _ in 0..2 {
        for suite in &SUITES[..5] {
            let (code, said) = repo.check(&[suite]);
            assert_eq!(code, 0, "{said}");
            assert!(said.contains(&format!("{suite}: passed (tree ")), "{said}");
        }
    }
    assert_eq!(std::fs::read(repo.path().join(".git/index")).unwrap(), index, "the checkout's index is as it was");
    assert_eq!(repo.recorded(), [], "the last commit is not what was checked");

    repo.commit("exactly what was checked");
    let both: Vec<(&str, i32)> = SUITES[..5].iter().chain(&SUITES[..5]).map(|s| (*s, 0)).collect();
    assert_eq!(repo.recorded(), pairs(&both));
    // Its own line names the same tree, and the record how it was run.
    let tree = repo.git(&["rev-parse", "HEAD^{tree}"]);
    for check in repo.notes() {
        assert!(check.tail.contains(&format!("{}: passed (tree {}, ", check.name, &tree[..7])), "{}", check.tail);
        assert_eq!(check.cmd, format!("scripts/check.sh --run {}", check.name));
    }

    repo.write("a.txt", "and one more change\n");
    repo.commit("not what was checked");
    assert_eq!(repo.recorded(), []);
}

/// The command lines of CI and the scope of each suite: a change here is a
/// change of what the name means (docs/DEVELOPMENT.md, Named checks).
#[test]
fn each_suite_runs_its_whole_scope() {
    let repo = Repo::new();
    for (suite, runs) in [
        ("rust-format", "cargo fmt --all --check,"),
        ("rust-clippy", "cargo clippy --workspace --all-targets --locked -- -D warnings,"),
        ("rust-tests", "cargo nextest run --locked --workspace --no-fail-fast, required=1"),
        (
            "protocol-contract",
            "cargo test --locked --no-fail-fast -p et-proto -p et-transcript -p et-link --lib --test contract --test transcripts, required=1",
        ),
        (
            "live-integration",
            "cargo nextest run --locked --no-fail-fast -p et-link -p etd --test live --test manymux --test daemon, required=1",
        ),
    ] {
        let (code, said) = repo.check(&[suite]);
        assert_eq!(code, 0, "{said}");
        assert!(said.contains(runs), "{suite}: {said}");
    }
}

#[test]
fn a_focused_run_never_stands_for_its_suite() {
    let repo = Repo::new();
    for (suite, runs) in [
        ("rust-format", "cargo fmt --check -p etd,"),
        ("rust-clippy", "cargo clippy --all-targets --locked -p etd -- -D warnings,"),
        // With --workspace, cargo would test every crate.
        ("rust-tests", "cargo nextest run --locked --no-fail-fast -p etd, required=1"),
        ("protocol-contract", "--test transcripts -p etd,"),
        ("live-integration", "--test daemon -p etd, required=1"),
    ] {
        let (code, said) = repo.check(&[suite, "-p", "etd"]);
        assert_eq!(code, 0, "{said}");
        assert!(said.contains(runs), "{suite}: {said}");
        assert!(said.contains(&format!("{suite} (focused): only \"-p etd\", it does not stand for {suite}")), "{said}");
    }
    let names: Vec<String> = repo.recorded().into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, SUITES[..5].iter().map(|s| format!("{s} (focused)")).collect::<Vec<_>>());

    // The suites that have no parts, and names that are none: nothing runs.
    for args in [&["macos-check", "x"][..], &["ios-check", "x"], &["rest"], &["rust-tests (focused)"], &[""], &[]] {
        let (code, said) = repo.check(args);
        assert_eq!(code, 2, "{args:?}: {said}");
        assert!(!said.contains("cargo "), "{args:?}: {said}");
    }
    assert_eq!(repo.recorded().len(), 5);
}

#[test]
fn a_failure_keeps_its_exit_code_and_its_output() {
    let repo = Repo::new();
    repo.cargo("echo 'test it_works ... FAILED'; exit 101");
    let (code, said) = repo.check(&["rust-tests"]);
    assert_eq!(code, 101, "{said}");
    assert_eq!(repo.check(&["rust-clippy", "-p", "etd"]).0, 101);
    // It passes afterwards: the failure stays.
    repo.cargo("true");
    assert_eq!(repo.check(&["rust-tests"]).0, 0);
    assert_eq!(repo.recorded(), pairs(&[("rust-tests", 101), ("rust-clippy (focused)", 101), ("rust-tests", 0)]));
    let tail = &repo.notes()[0].tail;
    assert!(tail.contains("test it_works ... FAILED") && tail.contains("rust-tests: FAILED, exit 101 (tree "), "{tail}");
}

/// nextest has no doc tests: cargo runs them after it, and the two are one
/// result, whichever of them fails.
#[test]
fn the_doc_tests_are_a_part_of_rust_tests() {
    let repo = Repo::new();
    let docs = "cargo test --doc --locked --workspace --no-fail-fast, required=1";
    let nextest = "case \"$*\" in nextest*) echo 'FAIL it_works'; exit";
    for (does, code, last) in [
        ("true".to_string(), 0, "The doc tests passed."),
        ("case \"$*\" in *--doc*) exit 101 ;; esac".to_string(), 101, docs),
        // What failed is in the record, not pushed out by the doc tests.
        (format!("{nextest} 100 ;; esac; for i in 1 2 3 4 5; do printf '0 tests\\n%.0s' 1 2 3 4 5; done"), 100, "FAIL it_works"),
        // "No test matches" is not check.sh's 4, "the checkout changed".
        (format!("{nextest} 4 ;; esac"), 1, "FAIL it_works"),
    ] {
        repo.cargo(&does);
        let (exit, said) = repo.check(&["rust-tests"]);
        assert_eq!(exit, code, "{said}");
        let tail = said_of(&repo, "rust-tests");
        assert!(tail.contains(last), "{last}: {tail}");
    }
    // A part of the tests has none.
    let (_, said) = repo.check(&["rust-tests", "-p", "etd"]);
    assert!(!said.contains("doc tests") && !said.contains("--doc"), "{said}");
}

#[test]
fn what_is_missing_is_named_and_the_suite_fails() {
    let repo = Repo::new();
    repo.program("node", "echo v20.0.0");
    std::fs::remove_file(repo.bin("mm")).unwrap();
    let (code, said) = repo.check(&["rust-tests"]);
    assert_eq!(code, 3, "{said}");
    assert!(!said.contains("cargo nextest") && !said.contains("cargo test"), "it did not run: {said}");
    let tail = repo.notes()[0].tail.clone();
    for what in ["missing: node 22.18 or later (PATH has 20.0.0)", "missing: mm at ", "rust-tests: DID NOT RUN"] {
        assert!(tail.contains(what), "{what}: {tail}");
    }
    assert_eq!(repo.check(&["live-integration"]).0, 3);
    // These need neither.
    assert_eq!(repo.check(&["protocol-contract"]).0, 0);
    // A focused run may not either: a test that does fails there by itself.
    assert_eq!(repo.check(&["rust-tests", "-p", "et-proto"]).0, 0);

    repo.program("rustc", "echo 'rustc 1.0.0 (abc 2026-01-01)'");
    let (code, said) = repo.check(&["rust-format"]);
    assert_eq!(code, 3, "{said}");
    assert!(said.contains("(PATH has 1.0.0)"), "{said}");
    // No rustup and, for one, no Mac or Xcode here: the PATH has none.
    for suite in ["ios-check", "macos-check"] {
        let (code, said) = repo.check(&[suite]);
        assert_eq!(code, 3, "{said}");
        assert!(said.contains("missing: rustup"), "{said}");
    }
    assert!(said_of(&repo, "macos-check").contains(if cfg!(target_os = "macos") { "missing: Xcode" } else { "missing: a Mac" }));
    let codes: Vec<i32> = repo.recorded().into_iter().map(|(_, code)| code).collect();
    assert_eq!(codes, [3, 3, 0, 0, 3, 3, 3]);
}

/// The recorded output of the last run of `name`.
fn said_of(repo: &Repo, name: &str) -> String {
    repo.notes().into_iter().rfind(|c| c.name == name).unwrap().tail
}

#[test]
fn a_checkout_that_changes_during_the_run_did_not_pass() {
    let repo = Repo::new();
    repo.cargo("echo more >>a.txt");
    let (code, said) = repo.check(&["rust-clippy"]);
    assert_eq!(code, 4, "{said}");
    assert!(said.contains("the checkout changed while it ran") && said.contains("  a.txt\n"), "{said}");
    // Its own failure says more.
    repo.cargo("echo more >>a.txt; exit 101");
    assert_eq!(repo.check(&["rust-clippy"]).0, 101);
    // What git ignores is no change, and a commit of what is checked neither.
    repo.write(".gitignore", "target\n");
    repo.cargo("touch target; git add -A; git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -q -m two");
    let (code, said) = repo.check(&["rust-clippy"]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(repo.recorded(), pairs(&[("rust-clippy", 0)]));
}

#[test]
fn without_etd_it_runs_and_says_that_nothing_is_recorded() {
    let repo = Repo::new();
    std::fs::remove_file(repo.bin("etd")).unwrap();
    repo.cargo("exit 101");
    let (code, said) = repo.check(&["rust-format"]);
    assert_eq!(code, 101, "{said}");
    assert!(said.contains("no etd on PATH, the result is not recorded"), "{said}");
    assert_eq!(repo.recorded(), []);
}

/// The names that the script knows, the guide and CI are the same ones.
#[test]
fn the_guide_and_ci_have_the_names() {
    let read = |file: &str| std::fs::read_to_string(root().join(file)).unwrap();
    let (_, listed) = Repo::new().check(&["--list"]);
    let names: Vec<&str> = listed.lines().map(|l| l.split(' ').next().unwrap()).collect();
    assert_eq!(names, SUITES);
    let guide = read("docs/DEVELOPMENT.md");
    for suite in SUITES {
        assert!(guide.contains(&format!("\n| `{suite}` | ")), "docs/DEVELOPMENT.md, Named checks: {suite}");
    }
    let ci = read(".github/workflows/ci.yml");
    for suite in ["rust-format", "rust-clippy", "rust-tests", "ios-check"] {
        assert!(ci.contains(&format!("run: scripts/check.sh {suite}\n")), "ci.yml: {suite}");
    }
}

/// The rules of the review, `.etd/checks.json` (Board #405): each check has a
/// name that the guide has, the suites are recorded with the command that the
/// rule wants, and `scripts/affected.sh` finds the same files as etd.
#[test]
fn the_rules_are_the_named_checks_and_affected_sh_reads_them() {
    let rules = Rules::read(&std::fs::read_to_string(root().join(RULES_FILE)).unwrap()).unwrap();
    let guide = std::fs::read_to_string(root().join("docs/DEVELOPMENT.md")).unwrap();
    let repo = Repo::new();
    for rule in &rules.checks {
        assert!(
            guide.contains(&format!("`{}`", rule.name)) || guide.contains(&format!("--name {}", rule.name)),
            "{} is in no guide",
            rule.name
        );
        if SUITES.contains(&rule.name.as_str()) && !rule.name.starts_with("macos") {
            repo.check(&[&rule.name]);
            assert_eq!(repo.notes().last().unwrap().cmd, rule.cmd, "what a run of the whole check records");
        }
    }
    let rule = |name: &str| rules.checks.iter().find(|r| r.name == name).unwrap();
    assert!(!rule("macos-check").code.words.is_empty() && !rule("stress").paths.is_empty());

    // One change with a file for each kind of rule, and some for none.
    std::fs::create_dir_all(repo.path().join(".etd")).unwrap();
    for file in ["scripts/affected.sh", RULES_FILE] {
        std::fs::copy(root().join(file), repo.path().join(file)).unwrap();
    }
    for folder in ["crates/etd/src/live", "crates/et-link/src", "docs"] {
        std::fs::create_dir_all(repo.path().join(folder)).unwrap();
    }
    repo.write("crates/etd/src/gone.rs", "#[cfg(unix)]\n");
    repo.write("docs/a.md", "target_os\n");
    repo.commit("rules");
    let before = repo.git(&["rev-parse", "HEAD"]);
    for file in ["crates/etd/src/live/a.rs", "crates/et-link/src/b.rs", "crates/etd/src/lock.rs", "crates/etd/src/plain.rs", "docs/b c.md"]
    {
        repo.write(file, "// x\n");
    }
    repo.write("crates/etd/src/mac.rs", "#[cfg(target_os = \"macos\")]\n");
    repo.write("crates/etd/src/gone.rs", "// no more\n");
    repo.write("docs/a.md", "target_os!\n");
    repo.commit("change");
    let after = repo.git(&["rev-parse", "HEAD"]);
    let out = Command::new("scripts/affected.sh").args([&before, &after]).current_dir(repo.path()).output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{said}{}", String::from_utf8_lossy(&out.stderr));
    let found = etd::evidence::found(&repo.path(), &before, &before, &after);
    for (word, name) in [("macos", "macos-check"), ("lifecycle", "stress")] {
        let affected: Vec<&str> = said.lines().filter_map(|l| l.strip_prefix(word)?.strip_prefix(' ')).collect();
        let need = found.needs.as_ref().unwrap().iter().find(|n| n.name == name).unwrap();
        assert!(!affected.is_empty() && need.more == 0, "{word}: {said}");
        assert_eq!(affected, need.files, "{word}");
    }
    assert!(said.contains("macos crates/etd/src/gone.rs") && !said.contains("docs/"), "{said}");
}

/// AGENTS.md and the guide name only scripts and checks that are there.
#[test]
fn the_guides_name_what_is_there() {
    for guide in ["AGENTS.md", "docs/DEVELOPMENT.md"] {
        let text = std::fs::read_to_string(root().join(guide)).unwrap();
        let word =
            |at: usize, more: &str| text[at..].chars().take_while(|c| c.is_ascii_alphanumeric() || more.contains(*c)).collect::<String>();
        for (at, _) in text.match_indices("scripts/") {
            let path = word(at, "/-_.").trim_end_matches('.').to_string();
            assert!(root().join(&path).exists(), "{guide}: {path} is not there");
        }
        for (at, start) in text.match_indices("check.sh ") {
            // A word of the sentence has no dash, each name of a check has.
            let suite = word(at + start.len(), "-");
            assert!(!suite.contains('-') || SUITES.contains(&suite.as_str()), "{guide}: check.sh {suite} is no check");
        }
    }
}
