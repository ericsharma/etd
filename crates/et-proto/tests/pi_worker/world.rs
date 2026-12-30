//! A world in one temporary folder: a Board (the real record and rules, in a
//! file), an origin and a checkout of it, a clock, and the owner. Nothing here
//! knows the etd, the Board or a login of the machine that runs the tests.
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use et_proto::board::{Ask, Board, Caller, Change, NewTask, Op, Outcome, Reply, Status, Task, Who};
use serde::de::DeserializeOwned;
use serde::Serialize;

use super::desk::{append, Answer, Request, Run, Tool};
use super::policy::{Ceilings, Price};

pub const START: u64 = 1_800_000_000;
pub const MACHINE: &str = "lab";
const BRANCH: &str = "task-1";

pub struct World {
    pub root: PathBuf,
}

/// Exclusive, until it is dropped.
pub struct Lock(#[allow(dead_code)] std::fs::File);

impl World {
    /// Task #1 of `shop`, given to this worker with `most` to spend.
    pub fn new(root: &Path) -> World {
        let world = World { root: root.to_path_buf() };
        world.write("clock.json", &START);
        world.write("board.json", &Board::default());
        for dir in ["home", "tmp"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        let git = |args: &[&str]| world.command("git", root).args(args).output().unwrap();
        git(&["init", "-q", "--bare", "-b", "main", "origin.git"]);
        git(&["clone", "-q", "origin.git", "checkout"]);
        world.sh(&format!("git checkout -q -b main && echo one > work && git add work && git commit -qm one && git push -q origin main && git checkout -q -b {BRANCH}")).unwrap();
        let task = NewTask {
            title: "Add a line".into(),
            body: "Add a line to work.".into(),
            project: Some("shop".into()),
            for_: Some(Who::Anyone),
            after: vec![],
            refs: vec![],
            needs: vec![],
            anyway: false,
            choices: vec![],
            questions: vec![],
        };
        world.owner(Op::Add { task });
        world
    }

    /// The owner starts #1 here, and the worker reports. As Autopilot would,
    /// with a branch and a budget.
    pub fn started(self) -> World {
        self.owner(Op::Start { id: 1, on: MACHINE.into(), with: vec![] });
        let mut board = self.board();
        board.tasks[0].branch = BRANCH.into();
        board.tasks[0].budget = Some(et_proto::autopilot::Budget::new(self.now()));
        self.write("board.json", &board);
        self.agent(Op::Seen { state: "working".into(), about: String::new(), messages: false });
        let run = Run {
            task: 1,
            epoch: 0,
            most: Ceilings { calls: 40, secs: 3600, micro_usd: 1_000_000 },
            price: Price { input: 1_000_000, output: 5_000_000 },
            contained: false,
            naive: false,
            generation: self.now(),
            calls: 0,
            refused: 0,
            active: 0,
            last: self.now(),
            spent: 0,
            reserved: Default::default(),
            requests: 0,
        };
        self.write("run.json", &run);
        self
    }

    pub fn set(&self, change: impl FnOnce(&mut Run)) {
        let mut run = self.run();
        change(&mut run);
        self.write("run.json", &run);
    }

    pub fn run(&self) -> Run {
        self.read("run.json").unwrap()
    }

    pub fn now(&self) -> u64 {
        self.read("clock.json").unwrap()
    }

    pub fn later(&self, secs: u64) {
        self.write("clock.json", &(self.now() + secs));
    }

    // The Board.

    pub fn board(&self) -> Board {
        self.read("board.json").unwrap()
    }

    pub fn task(&self, id: u32) -> Task {
        self.board().tasks.into_iter().find(|t| t.id == id).unwrap()
    }

    pub fn me(&self) -> Who {
        Who::Agent(format!("{MACHINE}/{BRANCH}"))
    }

    pub fn ask(&self, by: Caller, op: Op) -> Outcome {
        let mut board = self.board();
        let out = board.apply(Ask { by, op }, MACHINE, self.now());
        self.write("board.json", &board);
        out
    }

    pub fn owner(&self, op: Op) -> Outcome {
        self.ask(Caller::You { project: String::new() }, op)
    }

    pub fn change(&self, id: u32, change: Change) -> Outcome {
        self.owner(Op::Change { id, change })
    }

    pub fn agent_as(&self, session: &str, op: Op) -> Reply {
        let by = Caller::Agent { session: session.into(), claude_session: "pi-1".into(), project: "shop".into(), cwd: String::new() };
        self.ask(by, op).reply
    }

    pub fn agent(&self, op: Op) -> Reply {
        self.agent_as(BRANCH, op)
    }

    /// How often #1 was delivered.
    pub fn deliveries(&self) -> usize {
        self.task(1).notes.iter().filter(|n| n.text.starts_with("delivered: ")).count()
    }

    pub fn questions(&self) -> usize {
        self.board().tasks.len() - 1
    }

    pub fn blocked(&self) -> Option<String> {
        match self.task(1).status {
            Status::Blocked { why } => Some(why),
            _ => None,
        }
    }

    // The checkout and origin.

    /// With nothing of the machine's environment but where its programs are.
    pub fn command(&self, program: &str, dir: &Path) -> Command {
        let mut command = Command::new(program);
        command.env_clear().env("PATH", std::env::var("PATH").unwrap()).current_dir(dir).stdin(Stdio::null());
        command.env("HOME", self.root.join("home")).env("TMPDIR", self.root.join("tmp"));
        command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
        for who in ["AUTHOR", "COMMITTER"] {
            command.env(format!("GIT_{who}_NAME"), "worker").env(format!("GIT_{who}_EMAIL"), "worker@example.invalid");
        }
        command
    }

    pub fn sh(&self, script: &str) -> Result<String, String> {
        let out = self.command("sh", &self.root.join("checkout")).args(["-c", script]).output().unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
        if out.status.success() {
            Ok(text(&out.stdout))
        } else {
            Err(text(&out.stderr))
        }
    }

    pub fn head(&self) -> String {
        self.sh("git rev-parse HEAD").unwrap()
    }

    /// The worker's branch at origin, or empty.
    pub fn at_origin(&self) -> String {
        let line = self.sh(&format!("git ls-remote origin refs/heads/{BRANCH}")).expect("origin answers");
        line.split_whitespace().next().unwrap_or_default().to_string()
    }

    /// Only from where the branch was: another one's commits are not lost.
    pub fn push(&self) -> Result<String, String> {
        let (at, head) = (self.at_origin(), self.head());
        self.sh(&format!("git push -q --force-with-lease=refs/heads/{BRANCH}:{at} origin HEAD:refs/heads/{BRANCH}"))?;
        append(&self.root.join("pushes.jsonl"), &head);
        Ok(head)
    }

    /// Lines of a file outside the checkout, which stands for what cannot be
    /// looked up or taken back: a payment, a deployment, an email.
    pub fn outside(&self) -> usize {
        self.lines::<serde_json::Value>("outside").len()
    }

    // Files.

    pub fn write(&self, name: &str, value: &impl Serialize) {
        let (path, tmp) = (self.root.join(name), self.root.join(format!("{name}.tmp")));
        let file = std::fs::File::create(&tmp).unwrap();
        serde_json::to_writer(&file, value).unwrap();
        file.sync_all().unwrap();
        std::fs::rename(tmp, path).unwrap();
    }

    pub fn read<T: DeserializeOwned>(&self, name: &str) -> Option<T> {
        std::fs::read(self.root.join(name)).ok().map(|bytes| serde_json::from_slice(&bytes).unwrap())
    }

    pub fn log(&self, name: &str, line: &impl Serialize) {
        append(&self.root.join(name), line);
    }

    pub fn lines<T: DeserializeOwned>(&self, name: &str) -> Vec<T> {
        let text = std::fs::read_to_string(self.root.join(name)).unwrap_or_default();
        text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    pub fn lock(&self) -> Lock {
        use std::os::fd::AsRawFd;
        let file = std::fs::File::create(self.root.join("lock")).unwrap();
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
        Lock(file)
    }

    // Crashes.

    /// The next `tool` ends the worker and the desk with SIGKILL, at `at`:
    /// "before" its effect, "after" it, or at the "reply".
    pub fn crash_at(&self, tool: &str, at: &str) {
        self.write("crash.json", &(tool, at));
    }

    pub fn crash(&self, tool: &Tool, at: &str) {
        let name = serde_json::to_value(tool).unwrap()["tool"].as_str().unwrap().to_string();
        if self.read::<(String, String)>("crash.json") != Some((name, at.to_string())) {
            return;
        }
        std::fs::remove_file(self.root.join("crash.json")).unwrap();
        self.log("crashes.jsonl", &at);
        // SAFETY: signals only: the worker that asked, then this process.
        unsafe {
            libc::kill(libc::getppid(), libc::SIGKILL);
            libc::kill(libc::getpid(), libc::SIGKILL);
        }
    }

    // Processes.

    /// This test program as another one of its processes (`main.rs`).
    pub fn process(&self, name: &str) -> Command {
        let mut command = self.command(std::env::current_exe().unwrap().to_str().unwrap(), &self.root);
        command.args(["--exact", name, "--nocapture"]).env("PI_WORLD", &self.root).stdout(Stdio::null());
        command
    }

    /// Asks the desk, in a process of its own.
    pub fn desk(&self, epoch: u32, request: &Request) -> Answer {
        let out = self.root.join(format!("answer-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let mut desk = self.process("desk_process");
        desk.env("PI_EPOCH", epoch.to_string()).env("PI_CALL", serde_json::to_string(request).unwrap()).env("PI_OUT", &out);
        assert!(desk.status().unwrap().success(), "the desk ended: {request:?}");
        serde_json::from_slice(&std::fs::read(out).unwrap()).unwrap()
    }
}
