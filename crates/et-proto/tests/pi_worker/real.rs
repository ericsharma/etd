//! The crashes of `main.rs`, with the real Pi 1.12.0 in RPC mode and the real
//! Pi Durable 1.12.0. The model is a list of steps, and nothing leaves the
//! machine. By hand, with the packages in a folder of their own:
//!
//! ```sh
//! PI_PACKAGES=<folder>/node_modules cargo test -p et-proto --test pi_worker -- --ignored --nocapture
//! ```
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Stdio;

use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Rpc,
    Durable,
    /// Its tools are said to be safe to run again.
    DurableReplay,
}

const KINDS: [Kind; 3] = [Kind::Rpc, Kind::Durable, Kind::DurableReplay];

fn packages() -> PathBuf {
    std::env::var("PI_PACKAGES").expect("PI_PACKAGES: a node_modules with Pi and Pi Durable").into()
}

impl World {
    fn with_pi(self) -> World {
        symlink(packages(), self.root.join("node_modules")).unwrap();
        for file in ["steps.mjs", "durable.mjs", "extension.mjs", "rpc.mjs"] {
            std::fs::copy(format!("{}/tests/pi_worker/{file}", env!("CARGO_MANIFEST_DIR")), self.root.join(file)).unwrap();
        }
        self
    }

    /// As `work`, with a real one. True: a crash ended it.
    fn pi(&self, kind: Kind, steps: &[Tool]) -> bool {
        self.set(|run| run.epoch += 1);
        if !is_ok(&self.desk(self.run().epoch, &Request::Resume)) {
            return false;
        }
        let crashes = self.lines::<String>("crashes.jsonl").len();
        let mut worker = self.command("node", &self.root);
        worker.arg(self.root.join(if kind == Kind::Rpc { "rpc.mjs" } else { "durable.mjs" }));
        worker.env("PI_WORLD", &self.root).env("PI_DESK", std::env::current_exe().unwrap()).env("PI_EPOCH", self.run().epoch.to_string());
        worker.env("PI_STEPS", serde_json::to_string(steps).unwrap()).stdout(Stdio::null());
        worker.env("PI_CLI", packages().join("@earendil-works/pi-coding-agent/dist/bundle/cli.js"));
        if kind == Kind::DurableReplay {
            worker.env("PI_REPLAY", "1");
        }
        let status = worker.status().unwrap();
        let crashed = self.lines::<String>("crashes.jsonl").len() > crashes;
        assert!(status.success() || crashed, "{kind:?}: {status}");
        crashed
    }

    /// Starts it until it has nothing more to do; the owner answers.
    fn pi_to_the_end(&self, kind: Kind, steps: &[Tool]) -> u32 {
        let mut crashes = 0;
        for _ in 0..4 {
            crashes += u32::from(self.pi(kind, steps));
            if self.questions() == 1 && !self.task(2).status.closed() {
                self.change(2, Change::Done { note: "two".into(), delivery: None });
            }
        }
        crashes
    }

    fn calls(&self, name: &str) -> usize {
        self.lines::<(String, Tool)>("calls.jsonl").iter().filter(|(_, t)| serde_json::to_value(t).unwrap()["tool"] == name).count()
    }
}

fn steps() -> Vec<Tool> {
    vec![Tool::TaskRead {}, edit("two"), Tool::Push {}, ask("Which word?"), deliver("a line")]
}

#[test]
#[ignore = "needs Pi and Pi Durable: PI_PACKAGES"]
fn real_crashes_around_effects_that_can_be_looked_up() {
    for kind in KINDS {
        for tool in ["push", "ask", "deliver"] {
            for at in POINTS {
                let dir = temp();
                let world = World::new(dir.path()).started().with_pi();
                world.crash_at(tool, at);
                let crashes = world.pi_to_the_end(kind, &steps());
                let seen = (crashes, world.pushes(), world.questions(), world.deliveries(), world.task(1).status.word());
                println!("{kind:?} {tool} {at}: asked {}x, made once, {} requests", world.calls(tool), world.run().requests);
                assert_eq!(seen, (1, 1, 1, 1, "review"), "{kind:?} {tool} {at}");
            }
        }
    }
}

#[test]
#[ignore = "needs Pi and Pi Durable: PI_PACKAGES"]
fn real_crashes_in_a_command_nobody_can_look_up() {
    let steps = [run("echo 1 >> ../outside")];
    for kind in KINDS {
        for naive in [true, false] {
            let dir = temp();
            let world = World::new(dir.path()).started().with_pi();
            world.set(|run| run.naive = naive);
            world.crash_at("run", "after");
            assert!(world.pi(kind, &steps));
            world.pi(kind, &steps);
            println!("{kind:?}, ledger {}: made {}x, blocked {}", !naive, world.outside(), world.blocked().is_some());
            assert_eq!((world.outside(), world.blocked().is_some()), if naive { (2, false) } else { (1, true) }, "{kind:?}");
        }
    }
}

/// A crash while the model answers. Both ask it again; what the first request
/// cost nobody has said, so all of it stays taken.
#[test]
#[ignore = "needs Pi and Pi Durable: PI_PACKAGES"]
fn real_crash_in_a_request_to_the_model() {
    for kind in KINDS {
        let dir = temp();
        let world = World::new(dir.path()).started().with_pi();
        world.crash_at("model", "after");
        world.pi_to_the_end(kind, &steps());
        let run = world.run();
        println!("{kind:?}: {} requests, {} settled, {} still taken", run.requests, run.spent, run.reserved.values().sum::<u64>());
        assert!(world.read::<(String, String)>("crash.json").is_none(), "it crashed");
        assert_eq!((world.deliveries(), run.reserved.len()), (1, 1), "{kind:?}");
    }
}

/// Durable alone keeps the wait; the answer is given once, also when a crash
/// comes before or after it is stored.
#[test]
#[ignore = "needs Pi and Pi Durable: PI_PACKAGES"]
fn real_long_wait_and_a_crash_at_the_answer() {
    for kind in KINDS {
        for at in ["", "before", "after"] {
            if kind == Kind::Rpc && !at.is_empty() {
                continue; // it has no signal: it is asked again
            }
            let dir = temp();
            let world = World::new(dir.path()).started().with_pi();
            assert!(!world.pi(kind, &steps()));
            let requests = world.run().requests;
            for _ in 0..3 {
                world.later(86_400);
                assert!(!world.pi(kind, &steps()));
            }
            assert_eq!(world.run().requests, requests, "a wait costs nothing");
            world.change(2, Change::Done { note: "two".into(), delivery: None });
            if !at.is_empty() {
                world.crash_at("signal", at);
                assert!(world.pi(kind, &steps()));
            }
            assert!(!world.pi(kind, &steps()));
            println!("{kind:?} {at}: signals {:?}, {} requests", world.lines::<serde_json::Value>("signals.jsonl"), world.run().requests);
            assert_eq!((world.questions(), world.deliveries(), world.task(1).status.word()), (1, 1, "review"), "{kind:?} {at}");
        }
    }
}

/// A power loss: SQLite's newest commits are gone (`synchronous = NORMAL`),
/// and origin and the Board have more than Durable remembers.
#[test]
#[ignore = "needs Pi and Pi Durable: PI_PACKAGES"]
fn real_durable_storage_from_before_the_effects() {
    let dir = temp();
    let world = World::new(dir.path()).started().with_pi();
    let files = || ["durable.sqlite", "durable.sqlite-wal", "durable.sqlite-shm"].map(|f| world.root.join(f));
    world.crash_at("push", "before");
    assert!(world.pi(Kind::Durable, &steps()));
    let old = files().map(|f| std::fs::read(f).ok());
    world.crash_at("ask", "after");
    assert!(world.pi(Kind::Durable, &steps()));
    assert_eq!((world.pushes(), world.questions()), (1, 1));
    for (file, bytes) in files().iter().zip(old) {
        match bytes {
            Some(bytes) => std::fs::write(file, bytes).unwrap(),
            None => drop(std::fs::remove_file(file)),
        }
    }
    world.pi_to_the_end(Kind::Durable, &steps());
    println!("push asked {}x", world.calls("push"));
    assert_eq!((world.pushes(), world.questions(), world.deliveries(), world.task(1).status.word()), (1, 1, 1, "review"));
}

/// What keeps a command in its checkout is the system, not Pi: the same
/// command as it is, and in a box of bubblewrap (`BWRAP`: its program).
#[test]
#[ignore = "needs bubblewrap: BWRAP"]
fn real_box_around_a_command() {
    let bwrap = std::env::var("BWRAP").expect("BWRAP: the program");
    let dir = temp();
    let world = World::new(dir.path()).started();
    std::fs::write(world.root.join("home/login"), "a secret").unwrap();
    let checkout = world.root.join("checkout");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let boxed = |script: &str, more: &[&str]| {
        let mut command = world.command(&bwrap, &checkout);
        for dir in ["/nix", "/bin", "/usr", "/lib", "/lib64"].iter().filter(|d| std::path::Path::new(d).exists()) {
            command.args(["--ro-bind", dir, dir]);
        }
        command.args(["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--unshare-all", "--die-with-parent", "--clearenv"]);
        // Links to the programs, on NixOS.
        for dir in ["/run/current-system", "/etc/profiles", "/etc/static"] {
            command.args(["--ro-bind-try", dir, dir]);
        }
        command.args(["--setenv", "PATH", &std::env::var("PATH").unwrap()]);
        command.arg("--bind").args([&checkout, &checkout]).arg("--chdir").arg(&checkout).args(more);
        let out = command.args(["bash", "-c", script]).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stderr).trim().to_string())
    };
    let free = |script: &str| world.command("bash", &checkout).args(["-c", script]).output().unwrap().status.success();
    let secret = format!("cat {}/home/login", world.root.display());
    let write = format!("echo 1 >> {}/outside", world.root.display());
    let net = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
    // A box without programs would refuse everything.
    let (works, said) = boxed("cat work && git status", &[]);
    assert!(works, "{said}");
    for (what, script) in [("read a login", &secret), ("reach the network", &net)] {
        let (made, said) = boxed(script, &[]);
        println!("{what}: without a box {}, in it {made} ({said})", free(script));
        assert!(free(script) && !made, "{what}");
    }
    // The box has an empty folder of that name, which goes with it.
    assert!(free(&write));
    boxed(&write, &[]);
    assert_eq!(world.outside(), 1, "only the one without a box");
    let commit = "echo two >> work && git -c user.name=w -c user.email=w@example.invalid commit -qam two";
    let (works, said) = boxed(commit, &[]);
    assert!(works, "in a clone of its own: {said}");
    // A slot of etd is a worktree: its commits go into the owner's .git, with
    // its hooks and settings.
    world.sh("git worktree add -q ../slot -b slot").unwrap();
    let slot = world.root.join("slot");
    let slot = slot.to_str().unwrap();
    let in_slot = format!("cd {slot} && {commit}");
    let only_slot = {
        let mut command = world.command(&bwrap, &world.root);
        command.args([
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--ro-bind",
            world.root.to_str().unwrap(),
            world.root.to_str().unwrap(),
        ]);
        command.args(["--bind", slot, slot, "--unshare-net", "bash", "-c", &in_slot]).output().unwrap()
    };
    assert!(!only_slot.status.success(), "a slot alone cannot commit");
    println!("commit in a slot with the slot alone: {}", String::from_utf8_lossy(&only_slot.stderr).trim());
    let (works, said) = boxed(&in_slot, &["--bind", slot, slot]);
    assert!(works, "with the whole .git: {said}");
}

/// What each needs to run one task with no crash.
#[test]
#[ignore = "needs Pi and Pi Durable: PI_PACKAGES"]
fn real_footprint() {
    for kind in KINDS {
        let dir = temp();
        let world = World::new(dir.path()).started().with_pi();
        let steps = [Tool::TaskRead {}, edit("two"), Tool::Push {}, deliver("a line")];
        let started = std::time::Instant::now();
        assert!(!world.pi(kind, &steps));
        assert_eq!(world.deliveries(), 1);
        let took = started.elapsed();
        let usage: serde_json::Value = world.read("usage.json").unwrap();
        let size = |f: &str| std::fs::metadata(world.root.join(f)).map_or(0, |m| m.len());
        let kept = match kind {
            Kind::Rpc => walk(&world.root.join("sessions")),
            _ => size("durable.sqlite") + size("durable.sqlite-wal"),
        };
        println!("{kind:?}: {} MB resident, {kept} bytes kept, {} ms", usage["rss"].as_u64().unwrap() / 1_000_000, took.as_millis());
    }
}

fn walk(dir: &std::path::Path) -> u64 {
    let entries = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap());
    entries.map(|e| if e.path().is_dir() { walk(&e.path()) } else { e.metadata().unwrap().len() }).sum()
}
