//! Shared by the Board's unit tests.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use et_proto::board::{Ask, Caller, Change, NewTask, Op, Reply, Task, Who};
use et_proto::confirm::owner;
use et_proto::network::Kind;
use iroh::Endpoint;

use super::gate::{gate, Here};
use super::store::{store, Store};
use crate::config::{self, Paths};
use crate::local::Connections;
use crate::network;

pub(super) fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

pub(super) fn board_file(dir: &Path) -> (Paths, PathBuf) {
    let paths = Paths::at(dir.into());
    let file = paths.board();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    (paths, file)
}

/// The Board's machine `hub`, whose home, programs and data are in `dir`.
/// `laptop` is in its network and is off.
pub(super) struct Hub {
    pub(super) dir: tempfile::TempDir,
    pub(super) paths: Paths,
    pub(super) store: Arc<Store>,
    pub(super) endpoint: Endpoint,
    pub(super) connections: Connections,
}

impl Hub {
    pub(super) async fn new() -> Hub {
        let dir = tempfile::tempdir().unwrap();
        let (paths, _) = board_file(dir.path());
        let store = store(&paths);
        let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal).bind().await.unwrap();
        network::ensure(&paths, endpoint.id(), "hub").unwrap();
        let laptop = iroh::SecretKey::from_bytes(&[7; 32]).public();
        network::admit(&paths, endpoint.id(), laptop, "laptop", Kind::Machine).unwrap();
        let mut env: crate::tmux::Env = std::env::vars().collect();
        env.insert("HOME".into(), dir.path().to_str().unwrap().into());
        env.insert("PATH".into(), format!("{}:{}", dir.path().join("bin").display(), std::env::var("PATH").unwrap()));
        for who in ["AUTHOR", "COMMITTER"] {
            env.insert(format!("GIT_{who}_NAME"), "t".into());
            env.insert(format!("GIT_{who}_EMAIL"), "t@t".into());
        }
        store.env.set(env).unwrap();
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        let hub = Hub { dir, paths, store, endpoint, connections: Connections::default() };
        // No session runs, and none starts.
        hub.script("mm", &format!("echo \"$*\" >> {}; [ \"$1\" != new ]", hub.at("mm.log").display()));
        hub
    }

    pub(super) fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub(super) fn script(&self, name: &str, body: &str) {
        crate::testing::script(&self.at("bin"), name, body);
    }

    pub(super) fn here(&self) -> Here<'_> {
        Here { endpoint: &self.endpoint, paths: &self.paths, connections: &self.connections, own: "hub" }
    }

    /// `~/etd`, a clone of `origin` with one commit, and its worktree and
    /// branch `task-1`, which has one more.
    pub(super) fn repository(&self) {
        let (origin, repo, tree) = (self.at("origin"), self.at("etd"), self.at("etd-task-1"));
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-q", "--bare", "-b", "main"]);
        git(self.dir.path(), &["clone", "-q", origin.to_str().unwrap(), repo.to_str().unwrap()]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(&repo, &["push", "-q", "origin", "HEAD:main"]);
        git(&repo, &["worktree", "add", "-q", "-b", "task-1", tree.to_str().unwrap()]);
        git(&tree, &["commit", "-q", "--allow-empty", "-m", "two"]);
    }

    /// From now on `git … <word> …` touches `<word>.at` and waits for `<word>.go`.
    pub(super) fn hold_git(&self, word: &str) {
        let real = std::env::split_paths(&std::env::var("PATH").unwrap()).map(|d| d.join("git")).find(|g| g.exists()).unwrap();
        let (at, go) = (self.at(&format!("{word}.at")), self.at(&format!("{word}.go")));
        let hold = format!("touch {}; while [ ! -e {} ]; do sleep 0.05; done", at.display(), go.display());
        self.script("git", &format!("case \" $* \" in *' {word} '*) {hold};; esac\nexec {} \"$@\"", real.display()));
    }

    pub(super) async fn held(&self, word: &str) {
        for _ in 0..1000 {
            if self.at(&format!("{word}.at")).exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        panic!("git {word} did not run");
    }

    pub(super) fn go(&self, word: &str) {
        std::fs::write(self.at(&format!("{word}.go")), "").unwrap();
    }

    /// The owner in the app asks it.
    pub(super) async fn ask(&self, op: Op) -> Reply {
        gate(&self.here(), Ask { by: owner(), op }, "hub", true).await
    }

    pub(super) async fn change(&self, id: u32, change: Change) -> Reply {
        self.ask(Op::Change { id, change }).await
    }

    /// Task #1 of `~/etd`, delivered from `machine/task-1` on its branch.
    pub(super) async fn delivered(&self, machine: &str) {
        let mut board = self.store.board.lock().await;
        let task = NewTask {
            title: "one".into(),
            body: String::new(),
            project: Some("etd".into()),
            for_: Some(Who::Anyone),
            after: vec![],
            refs: vec![],
            needs: vec![],
            anyway: false,
            choices: vec![],
            questions: vec![],
        };
        board.apply(Ask { by: owner(), op: Op::Add { task } }, "hub", 1);
        board.tasks[0].branch = "task-1".into();
        let worker = Caller::Agent { session: "task-1".into(), claude_session: "abc-1".into(), project: "etd".into(), cwd: String::new() };
        for change in [Change::Claim, Change::Deliver { note: "two".into(), tip: String::new(), delivery: None }] {
            board.apply(Ask { by: worker.clone(), op: Op::Change { id: 1, change } }, machine, config::now_secs());
        }
        assert_eq!(board.tasks[0].status.word(), "review");
    }

    pub(super) async fn task(&self) -> Task {
        self.store.board.lock().await.tasks[0].clone()
    }
}
