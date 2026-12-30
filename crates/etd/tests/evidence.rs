//! What a delivery says and what etd finds (Board #405), with the program:
//! a daemon that keeps the Board, an agent's commands, and a repository whose
//! main says which checks a change needs. In a box of its own.
use std::path::{Path, PathBuf};
use std::process::Stdio;

use et_proto::board::{Board, Caller, Change, NewTask, Op, Reply, Status, Who};
use et_proto::evidence::{Class, State, Verified};
use et_proto::review::Changes;
use et_proto::{board::Ask, confirm::owner};

#[path = "support/wait.rs"]
mod wait;
use wait::until;

const RULES: &str = r#"{"checks":[
  {"name":"tests","run":"./check tests","cmd":"sh ok.sh","paths":["*.rs"]},
  {"name":"lint","run":"./check lint","cmd":"sh ok.sh","paths":["*.rs"]},
  {"name":"mac","run":"./check mac","cmd":"sh no-mac.sh","paths":["*.rs"]},
  {"name":"types","run":"./check types","cmd":"sh ok.sh","paths":["*.rs"]},
  {"name":"nix","run":"./check nix","cmd":"sh ok.sh","paths":["flake.nix"]}]}"#;

struct World {
    dir: tempfile::TempDir,
    repo: PathBuf,
    _daemon: tokio::process::Child,
}

impl World {
    fn command(dir: &Path, program: &str) -> std::process::Command {
        let mut command = std::process::Command::new(program);
        command
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("SHELL", "/bin/sh")
            .env("HOME", dir.join("home"))
            .env("ETD_HOME", dir.join("etd"))
            .env("ETD_SOCKET", dir.join("run/etd.sock"))
            .env("TMUX_TMPDIR", dir.join("tmux"))
            .env("ETD_LOG_FILE", dir.join("etd.log"))
            .env("ETD_BOARD", etd::network::machine_name())
            // It never answers: the box has no network.
            .env("ETD_RELAYS", "http://127.0.0.1:9")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for who in ["AUTHOR", "COMMITTER"] {
            command.env(format!("GIT_{who}_NAME"), "t").env(format!("GIT_{who}_EMAIL"), "t@t");
        }
        command
    }

    /// Tasks #1 (on the branch `task-1`), #2 and #3 (on main), all of the
    /// agent `<this machine>/task-1`, and `~/app` on that branch.
    async fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        for name in ["home", "etd", "run", "tmux"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
            std::fs::set_permissions(dir.path().join(name), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        }
        // etd runs scripts with the login shell's environment.
        std::fs::write(dir.path().join("home/.profile"), format!("export PATH='{}'\n", std::env::var("PATH").unwrap())).unwrap();
        let machine = etd::network::machine_name();
        let agent = Caller::Agent { session: "task-1".into(), claude_session: "abc-1".into(), project: "app".into(), cwd: String::new() };
        let mut board = Board::default();
        for (title, now) in [("one", 1), ("two", 2), ("three", 3)] {
            let task = NewTask {
                title: title.into(),
                body: String::new(),
                project: Some("app".into()),
                for_: Some(Who::Anyone),
                after: vec![],
                refs: vec![],
                needs: vec![],
                anyway: true,
                choices: vec![],
                questions: vec![],
            };
            board.apply(Ask { by: owner(), op: Op::Add { task } }, &machine, now);
            board.apply(
                Ask { by: agent.clone(), op: Op::Change { id: now as u32, change: Change::Claim } },
                &machine,
                etd::config::now_secs(),
            );
        }
        board.tasks[0].branch = "task-1".into();
        let file = etd::config::Paths::at(dir.path().join("etd")).board();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, serde_json::to_vec(&board).unwrap()).unwrap();

        let mut daemon = tokio::process::Command::from(World::command(dir.path(), env!("CARGO_BIN_EXE_etd")));
        daemon.arg("run").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
        let daemon = daemon.spawn().unwrap();
        let socket = dir.path().join("run/etd.sock");
        until("etd has its socket", async || socket.exists()).await;

        let world = World { repo: dir.path().join("home/app"), dir, _daemon: daemon };
        let origin = world.dir.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        world.git_in(&origin, &["init", "-q", "--bare", "-b", "main"]);
        world.git_in(world.dir.path(), &["clone", "-q", origin.to_str().unwrap(), world.repo.to_str().unwrap()]);
        world.git(&["switch", "-q", "-C", "main"]);
        for (file, text) in
            [(".etd/checks.json", RULES), ("ok.sh", "exit 0\n"), ("no-mac.sh", "echo 'missing: a Mac'; exit 3\n"), ("a.rs", "a\n")]
        {
            world.write(file, text);
        }
        world.commit("one");
        world.git(&["tag", "v0.0.1"]);
        world.git(&["push", "-q", "origin", "main"]);
        world.git(&["switch", "-q", "-c", "task-1"]);
        world
    }

    fn git_in(&self, dir: &Path, args: &[&str]) -> String {
        let out = World::command(self.dir.path(), "git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn git(&self, args: &[&str]) -> String {
        self.git_in(&self.repo, args)
    }

    fn write(&self, file: &str, text: &str) {
        std::fs::create_dir_all(self.repo.join(file).parent().unwrap()).unwrap();
        std::fs::write(self.repo.join(file), text).unwrap();
    }

    fn commit(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// `etd <args>` of the agent, in the repository: its exit code, stdout and stderr.
    fn etd(&self, args: &[&str]) -> (i32, String, String) {
        let mut etd = World::command(self.dir.path(), env!("CARGO_BIN_EXE_etd"));
        etd.env("CLAUDECODE", "1").env("CLAUDE_CODE_SESSION_ID", "abc-1").env("MM_SESSION", "task-1");
        let out = etd.args(args).current_dir(&self.repo).stdin(Stdio::null()).output().unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (out.status.code().unwrap(), text(&out.stdout), text(&out.stderr))
    }

    fn ok(&self, args: &[&str]) -> String {
        let (code, out, err) = self.etd(args);
        assert_eq!(code, 0, "etd {args:?}: {out}{err}");
        out
    }

    fn changes(&self, id: &str) -> Changes {
        match serde_json::from_str(&self.ok(&["task", "changes", id, "--json"])).unwrap() {
            Reply::Changes { changes } => changes,
            other => panic!("{other:?}"),
        }
    }
}

fn rows(changes: &Changes) -> Vec<(&str, Class, State)> {
    changes.results.iter().map(|r| (r.name.as_str(), r.class, r.state)).collect()
}

/// A delivery from its checks to its release. Each stage is there only when
/// its own evidence is, and what the agent says is never one.
#[tokio::test]
async fn a_delivery_from_its_checks_to_its_release() {
    use Class::{Extra, Required};
    let world = World::new().await;
    world.write("a.rs", "b\n");
    // Before the commit, the agent sees what its change needs.
    let expected = world.ok(&["check", "--expected"]);
    assert!(expected.contains("needs 4 checks") && expected.contains("missing") && expected.contains("./check tests"), "{expected}");
    assert!(!expected.contains("nix"), "no flake.nix in it: {expected}");
    world.ok(&["check", "--name", "tests", "--", "sh", "ok.sh"]);
    world.ok(&["check", "--name", "lint", "--", "true"]); // by hand, under the name of the check
    assert_eq!(world.etd(&["check", "--name", "mac", "--", "sh", "no-mac.sh"]).0, 3);
    world.ok(&["check", "--name", "tests (focused)", "--", "true"]);
    let expected = world.ok(&["check", "--expected"]);
    assert!(expected.lines().any(|l| l.contains("tests ") && l.contains("passed")), "{expected}");
    let tip = world.commit("faster");
    let main = world.git(&["rev-parse", "origin/main"]);

    let words = ["--skipped", "the iPad=no simulator", "--ran", "mac=passed on mac-mini", "--ran", "types=passed", "--risk", "slow"];
    // lint ran only as another command: nothing goes to the owner, and the
    // agent gets the check with its command (Board #446). What it names
    // with --ran passes: mac did not run here, types not at all.
    let (code, out, err) = world.etd(&[&["task", "deliver", "1", "-m", "Faster."], &words[..]].concat());
    assert!(code != 0 && err.contains("nothing delivered: 1 required check") && err.contains("run: ./check lint"), "{out}{err}");
    assert!(!err.lines().any(|l| l.starts_with("  mac ") || l.starts_with("  types ")), "{err}");
    match serde_json::from_str(&world.ok(&["task", "show", "1", "--json"])).unwrap() {
        Reply::Task { task, .. } => assert!(matches!(task.status, Status::Doing { .. }), "{:?}", task.status),
        other => panic!("{other:?}"),
    }
    // Said why: delivered, and the review shows it as the agent's word.
    let words = [&words[..], &["--skipped", "lint=ran by hand"]].concat();
    world.ok(&[&["task", "deliver", "1", "-m", "Faster."], &words[..]].concat());
    let changes = world.changes("1");
    let first = [
        ("tests", Required, State::Passed),
        ("lint", Required, State::OtherCommand),
        ("mac", Required, State::NotRun),
        ("types", Required, State::Missing),
        ("tests (focused)", Extra, State::Passed),
    ];
    assert_eq!(rows(&changes), first);
    assert_eq!((changes.results[2].said.as_str(), changes.results[3].said.as_str()), ("passed on mac-mini", "passed"));
    assert_eq!(changes.usual, ["tests", "lint", "mac", "types"], "an older app lists only what is required");
    let delivery = changes.delivery.as_ref().unwrap();
    assert_eq!((delivery.source.as_str(), delivery.base.as_str(), changes.tip.as_str()), (tip.as_str(), main.as_str(), tip.as_str()));
    let stages = changes.stages.as_ref().unwrap();
    assert_eq!((stages.verified, stages.accepted.is_none(), stages.merged), (Verified::Incomplete, true, false));
    assert_eq!((stages.release.as_str(), stages.last_release.as_str()), ("", "v0.0.1"));
    let shown = world.ok(&["task", "changes", "1"]);
    for part in [
        "Required checks on",
        "Other runs on",
        "the agent says: passed on mac-mini",
        "Skipped: the iPad: no simulator",
        "Skipped: lint: ran by hand",
        "accepted     no",
        "released     no: not in v0.0.1",
    ] {
        assert!(shown.contains(part), "{part}: {shown}");
    }

    // The branch moves after the delivery: what passed is on an older commit.
    world.write("a.rs", "c\n");
    let moved = world.commit("one more");
    let changes = world.changes("1");
    assert_eq!((changes.tip.as_str(), changes.delivered.as_str()), (moved.as_str(), tip.as_str()));
    assert_eq!(rows(&changes)[..4].iter().map(|r| r.2).collect::<Vec<_>>(), [State::Older, State::Missing, State::Older, State::Missing]);
    assert_eq!(changes.results[0].run.as_ref().unwrap().commit, tip);
    assert_eq!(changes.stages.unwrap().verified, Verified::Incomplete);

    // All of them, on that commit.
    for name in ["tests", "lint", "types"] {
        world.ok(&["check", "--name", name, "--", "sh", "ok.sh"]);
    }
    // As a machine that has all it needs records it.
    let note = r#"{"name":"mac","cmd":"sh no-mac.sh","code":0,"at":5,"secs":1,"by":"mac/a","tail":"ok"}"#;
    world.git(&["notes", "--ref", et_proto::review::NOTES_REF, "append", "-m", note, "HEAD^{tree}"]);
    let changes = world.changes("1");
    let stages = changes.stages.as_ref().unwrap();
    assert_eq!((stages.verified, stages.merged, stages.release.as_str()), (Verified::Passed, false, ""));

    // Merged, and waiting for a release: neither accepted nor released.
    world.git(&["push", "-q", "origin", "HEAD:main"]);
    world.git(&["fetch", "-q", "origin"]);
    let changes = world.changes("1");
    let stages = changes.stages.as_ref().unwrap();
    assert_eq!((changes.commits.len(), stages.merged, stages.main_tip.as_str()), (2, true, moved.as_str()));
    assert_eq!((stages.verified, stages.accepted.is_none(), stages.release.as_str()), (Verified::Passed, true, ""));
    assert!(world.ok(&["task", "changes", "1"]).contains("released     no: not in v0.0.1"));
    // Then a tag has it.
    world.git(&["tag", "v0.0.2"]);
    let stages = world.changes("1").stages.unwrap();
    assert_eq!((stages.release.as_str(), stages.accepted.is_none()), ("v0.0.2", true), "a release is no Accept");
}

/// Board #474: checked, then rebased onto a commit of someone else that
/// changes no file of the work: `--expected` says that the results count, the
/// delivery goes through, and the review has them as of the commit before.
#[tokio::test]
async fn a_delivery_after_a_clean_rebase_keeps_its_results() {
    let world = World::new().await;
    world.write("a.rs", "b\n");
    for name in ["tests", "lint", "types"] {
        world.ok(&["check", "--name", name, "--", "sh", "ok.sh"]);
    }
    let checked = world.commit("faster");
    world.git(&["switch", "-q", "main"]);
    world.write("other.rs", "x\n");
    world.commit("of someone else");
    world.git(&["push", "-q", "origin", "main"]);
    world.git(&["switch", "-q", "task-1"]);
    world.git(&["rebase", "-q", "origin/main"]);
    let tip = world.git(&["rev-parse", "HEAD"]);

    let expected = world.ok(&["check", "--expected"]);
    let line = |name: &str| expected.lines().find(|l| l.trim_start().starts_with(name)).unwrap_or_else(|| panic!("{expected}"));
    assert!(line("tests ").contains(&format!("passed on {}, before the rebase: it counts", &checked[..7])), "{expected}");
    assert!(line("mac ").contains("missing") && !expected.contains("./check tests"), "{expected}");
    // Only what has no result at all is held.
    let (code, out, err) = world.etd(&["task", "deliver", "1", "-m", "Faster."]);
    assert!(code != 0 && err.contains("nothing delivered: 1 required check") && err.contains("./check mac"), "{out}{err}");
    world.ok(&["task", "deliver", "1", "-m", "Faster.", "--skipped", "mac=no Mac here"]);
    let changes = world.changes("1");
    assert_eq!(changes.tip, tip);
    assert_eq!(rows(&changes).iter().map(|r| r.2).collect::<Vec<_>>(), [State::Older, State::Older, State::Missing, State::Older]);
    let run = changes.results[0].run.as_ref().unwrap();
    assert_eq!((run.commit.as_str(), run.code), (checked.as_str(), 0));
    assert_eq!(changes.stages.unwrap().verified, Verified::Incomplete, "not on exactly this commit");
    assert!(world.ok(&["task", "changes", "1"]).contains(&format!("(passed on {}", &checked[..7])));
}

/// Work on main, closed with `done`: its commit says what it was; a text
/// alone names no commit, and nothing is made up for it.
#[tokio::test]
async fn work_on_main_is_looked_up_by_its_commit() {
    let world = World::new().await;
    world.git(&["switch", "-q", "main"]);
    let base = world.git(&["rev-parse", "HEAD"]);
    for text in ["b\n", "c\n"] {
        world.write("a.rs", text);
        world.commit(text.trim());
    }
    world.git(&["push", "-q", "origin", "main"]);
    let (code, _, said) = world.etd(&["task", "done", "2", "-m", "x", "--commit", "HEAD", "--base", "HEAD"]);
    assert!(code != 0 && said.contains("not a commit before"), "{said}");
    world.ok(&["task", "done", "2", "-m", "Two commits.", "--commit", "HEAD", "--base", "HEAD~2"]);
    let changes = world.changes("2");
    assert_eq!((changes.commits.len(), changes.fork.as_str(), changes.branch.as_str()), (2, base.as_str(), ""));
    let stages = changes.stages.as_ref().unwrap();
    assert_eq!(
        (stages.verified, stages.accepted.is_none(), stages.merged),
        (Verified::Incomplete, true, true),
        "done by the agent, not accepted"
    );
    assert!(world.ok(&["task", "show", "2"]).contains("its checks, merge and release: etd task changes 2"));

    world.ok(&["task", "done", "3", "-m", "Only text."]);
    let (code, _, said) = world.etd(&["task", "changes", "3"]);
    assert!(code != 0 && said.contains("no delivery names its commit"), "{said}");
    let task = match serde_json::from_str(&world.ok(&["task", "show", "3", "--json"])).unwrap() {
        Reply::Task { task, .. } => task,
        other => panic!("{other:?}"),
    };
    assert!(matches!(task.status, Status::Done { .. }) && task.delivery.is_none() && task.accepted.is_none());
    // The options go with these two commands only.
    let (code, _, said) = world.etd(&["task", "note", "3", "-m", "x", "--skipped", "y"]);
    assert!(code != 0 && said.contains("go with deliver or done"), "{said}");
}
