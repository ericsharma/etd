//! Pi as a Logbook source (etd 005, docs/PI.md). Pi keeps no list of what
//! runs, and two of them in one folder write files that nobody can tell
//! apart. etd's Pi extension (`crates/etd/pi/etd.ts`, installed only by
//! `etd agents setup pi --write`) writes one file for each process,
//! `<agent dir>/etd/live/<pid>.json`: its session id, its session file and
//! the entry it is at. etd believes it only when the file is this user's
//! own, the process runs Pi and started when the file says, and the session
//! file is in Pi's sessions folder with that id in its header. Without it, a
//! Pi runs as any program in a terminal: etd records nothing of it and says
//! what is missing (`AgentProcess::missing`).
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{bail, Context};
use et_proto::logbook::valid_session_id;
use serde::Deserialize;

use super::jsonl::{self, Tree};
use super::processes::{self, Process};
use super::reader::{alive, Live, Reader, States};
use crate::tmux::Env;

/// The extension, as `etd agents setup pi` shows and installs it.
pub const EXTENSION: &str = include_str!("../../pi/etd.ts");
/// The registration format that this etd reads (the extension's `FORMAT`).
const FORMAT: u32 = 1;
/// A process started this long before or after its file says: still the one.
const SLACK: u64 = 2;
/// The most of a session file that is read for a branch before its tail.
const WHOLE: u64 = 256 << 20;
/// How much of a session file's end is read for its last entry.
const LAST: u64 = 1 << 20;

/// What the extension writes, and says when it connects (live/channel.rs).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Registration {
    #[serde(default)]
    etd: u32,
    pub pid: u32,
    pub started: u64,
    pub session_id: Option<String>,
    pub session_file: Option<String>,
    pub leaf: Option<String>,
    #[serde(default)]
    pub cwd: String,
    /// Unix milliseconds: when the extension wrote it.
    #[serde(default)]
    pub updated: u64,
}

/// A Pi that its extension registered, and that runs now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Registered {
    pub pid: u32,
    pub cwd: String,
    /// Empty: none (a broken file).
    pub session_id: String,
    /// As the extension said it last: `leaf_now` for where Pi is.
    pub leaf: Option<String>,
    /// Unix milliseconds: when `leaf` was so.
    pub updated: u64,
    /// None: `--no-session`, no file yet (Pi writes it with its first
    /// reply), or not one that etd believes.
    pub transcript: Option<PathBuf>,
    /// `AgentProcess::missing`.
    pub missing: Vec<String>,
}

#[derive(Debug)]
pub struct Pi {
    /// `PI_CODING_AGENT_DIR`, else `~/.pi/agent`.
    dir: PathBuf,
    /// `PI_CODING_AGENT_SESSION_DIR`, else `<dir>/sessions`.
    sessions: PathBuf,
    states: States,
    /// By session file: its size, and its last entry then.
    last: HashMap<PathBuf, (u64, Option<String>)>,
}

/// `$variable` of the login environment, else `default`.
fn dir_of(env: &Env, variable: &str, default: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    env.get(variable).filter(|d| !d.is_empty()).map(PathBuf::from).or_else(default)
}

/// Pi's own folder.
pub(crate) fn agent_dir(env: &Env) -> Option<PathBuf> {
    dir_of(env, "PI_CODING_AGENT_DIR", || Some(crate::ops::home(env).ok()?.join(".pi/agent")))
}

/// Where the extension goes.
pub(crate) fn extension_file(env: &Env) -> Option<PathBuf> {
    Some(agent_dir(env)?.join("extensions/etd.ts"))
}

/// Where etd listens for the extension (live/channel.rs).
pub(crate) fn socket_file(env: &Env) -> Option<PathBuf> {
    Some(agent_dir(env)?.join("etd/etd.sock"))
}

/// Whether etd's extension is installed for Pi.
pub(crate) fn installed(env: &Env) -> bool {
    extension_file(env).is_some_and(|file| ours(&file))
}

/// A file that etd wrote: any version of its extension.
fn ours(file: &Path) -> bool {
    let first = EXTENSION.lines().next().unwrap_or_default();
    fs::read_to_string(file).is_ok_and(|text| text.lines().next() == Some(first))
}

impl Pi {
    pub fn at(dir: PathBuf, sessions: PathBuf) -> Self {
        Self { dir, sessions, states: States::default(), last: HashMap::new() }
    }

    pub fn from_env(env: &Env) -> Option<Self> {
        let dir = agent_dir(env)?;
        let sessions = dir_of(env, "PI_CODING_AGENT_SESSION_DIR", || Some(dir.join("sessions")))?;
        Some(Self::at(dir, sessions))
    }

    /// Where Pi keeps its session files.
    pub(crate) fn sessions(&self) -> &Path {
        &self.sessions
    }

    /// Each Pi that runs now with a registration that holds. One whose
    /// process is gone, or is another process now, loses its file.
    pub(crate) fn registered(&self) -> Vec<Registered> {
        let live = self.dir.join("etd/live");
        let Ok(files) = fs::read_dir(&live) else { return Vec::new() };
        let mut pis: Option<Vec<Process>> = None;
        let mut found = Vec::new();
        for path in files.flatten().map(|entry| entry.path()) {
            let Some(registration) = own_file(&path) else { continue };
            let running = pis.get_or_insert_with(|| processes::running("pi"));
            let process = running.iter().find(|p| p.pid == registration.pid);
            let same = process.is_some_and(|p| p.started.abs_diff(registration.started) <= SLACK);
            if !same {
                // The pid can run a Pi still that the look before missed.
                if !alive(registration.pid) || process.is_some() || !processes::is(registration.pid, "pi") {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            found.push(self.check(registration));
        }
        found.sort_by_key(|r| r.pid);
        found
    }

    /// What etd can do for a registered Pi.
    fn check(&self, registration: Registration) -> Registered {
        let session_id = registration.session_id.filter(|id| valid_session_id(id)).unwrap_or_default();
        let transcript = registration.session_file.as_deref().and_then(|file| self.session_file(Path::new(file), &session_id));
        let mut missing = Vec::new();
        if transcript.is_none() {
            missing.push("transcript".into());
        }
        if registration.leaf.is_none() {
            missing.push("branch".into());
        }
        let Registration { pid, cwd, leaf, updated, .. } = registration;
        Registered { pid, cwd, session_id, leaf, updated, transcript, missing }
    }

    /// `file`, if it is a session file of Pi's for `session_id`: in its
    /// sessions folder, named after it, with it in its header.
    pub(crate) fn session_file(&self, file: &Path, session_id: &str) -> Option<PathBuf> {
        if session_id.is_empty() {
            return None;
        }
        let file = file.canonicalize().ok()?;
        let sessions = self.sessions.canonicalize().ok()?;
        let name = file.file_name()?.to_str()?;
        if !file.starts_with(&sessions) || !name.ends_with(&format!("_{session_id}.jsonl")) || !file.is_file() {
            return None;
        }
        let mut header = Vec::new();
        BufReader::new(fs::File::open(&file).ok()?.take(64 << 10)).read_until(b'\n', &mut header).ok()?;
        let header: serde_json::Value = serde_json::from_slice(&header).ok()?;
        (header["type"] == "session" && header["id"] == session_id).then_some(file)
    }
}

/// The entry that the Pi with this conversation is at, as its registration
/// says now.
pub(crate) fn leaf_of(env: &Env, session_id: &str) -> Option<String> {
    let files = fs::read_dir(agent_dir(env)?.join("etd/live")).ok()?;
    let mine = |r: &Registration| r.session_id.as_deref() == Some(session_id) && alive(r.pid);
    files.flatten().filter_map(|entry| own_file(&entry.path())).find(mine)?.leaf
}

/// A registration in a file of this user's own that nobody else can write,
/// named after its process.
fn own_file(path: &Path) -> Option<Registration> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    // SAFETY: only reads a number.
    let me = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != me || meta.mode() & 0o022 != 0 || path.extension()? != "json" {
        return None;
    }
    let registration: Registration = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let named = path.file_stem()?.to_str()? == registration.pid.to_string();
    (named && registration.etd == FORMAT).then_some(registration)
}

impl Registered {
    /// The entry that Pi is at, while the registration `holds`; None while
    /// Pi writes a turn (it is at its file's last entry then), and without a
    /// session file. Also said when it is the last entry: a reader that
    /// shows another branch comes back to it after `/tree`.
    pub(crate) fn leaf_now(&self) -> Option<&str> {
        let file = fs::metadata(self.transcript.as_ref()?).ok()?;
        self.leaf.as_deref().filter(|_| holds(&file, self.updated))
    }
}

impl Reader for Pi {
    fn agent(&self) -> &'static str {
        "pi"
    }

    fn live(&mut self) -> Vec<Live> {
        let registered = self.registered();
        let with_file = registered.into_iter().filter_map(|r| Some((r.transcript.clone()?, r)));
        let with_file: Vec<_> = with_file.collect();
        with_file
            .into_iter()
            .map(|(transcript, r)| {
                let status = self.states.of("pi", &transcript);
                let leaf = r.leaf.filter(|leaf| self.elsewhere(&transcript, leaf, r.updated));
                Live { agent: "pi", pid: r.pid, session_id: r.session_id, cwd: r.cwd, status, transcript, leaf }
            })
            .collect()
    }
}

impl Pi {
    /// Whether Pi is at `leaf`, and that is not the last entry of
    /// `transcript`: `/tree` with no new line. Only a registration that
    /// `holds` says so.
    fn elsewhere(&mut self, transcript: &Path, leaf: &str, updated: u64) -> bool {
        let Ok(meta) = fs::metadata(transcript) else { return false };
        if !holds(&meta, updated) {
            return false;
        }
        let size = meta.len();
        let last = match self.last.get(transcript) {
            Some((at, last)) if *at == size => last.clone(),
            _ => {
                let last = last_entry(transcript);
                self.last.retain(|path, _| path.exists());
                self.last.insert(transcript.to_path_buf(), (size, last.clone()));
                last
            }
        };
        last.as_deref() != Some(leaf)
    }
}

/// Whether the leaf of a registration written at `updated` is where Pi is
/// now: only when the session file has not changed since. An entry that Pi
/// writes is the selected one, and the extension says so only at the end of
/// a turn.
fn holds(file: &fs::Metadata, updated: u64) -> bool {
    let written = file.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    written.is_some_and(|t| t.as_millis() as u64 <= updated)
}

/// The id of the last entry of the session file `path`, as a file that Pi
/// opens is at it.
fn last_entry(path: &Path) -> Option<String> {
    let mut tree = Tree::default();
    for line in jsonl::tail(path, LAST).ok()?.split(|&b| b == b'\n') {
        tree.add(0, line);
    }
    tree.leaf().map(String::from)
}

/// The lines of the branch that ends at `leaf`, from the end of `path` (a
/// session file, or the archive's copy of one): its last `tail` bytes, or
/// more of it when `leaf` or the start of its branch is before them.
pub(crate) fn branch_tail(path: &Path, leaf: &str, tail: u64) -> std::io::Result<Vec<u8>> {
    let read = |lines: &[u8]| {
        let mut tree = Tree::default();
        for line in lines.split(|&b| b == b'\n') {
            tree.add(0, line);
        }
        tree
    };
    let lines = jsonl::tail(path, tail)?;
    let mut tree = read(&lines);
    let whole;
    if !tree.has(leaf) {
        whole = jsonl::tail(path, WHOLE)?;
        tree = read(&whole);
    }
    tree.select(leaf);
    Ok(tree.branch().into_iter().flat_map(|(_, line)| line.iter().copied().chain(*b"\n")).collect())
}

/// `etd agents setup pi [--write|--undo]`: shows the extension, installs it
/// for all of the user's Pi sessions, or removes it. Nothing else of Pi's
/// changes: not its settings, packages or the projects it trusts.
pub fn setup(how: Option<&str>, env: &Env) -> anyhow::Result<()> {
    let file = extension_file(env).context("no home folder")?;
    let theirs = file.exists() && !ours(&file);
    match how {
        None => {
            let own = agent_dir(env).context("no home folder")?.join("etd");
            println!("Pi: this extension tells etd which session each Pi process writes, and where in it Pi is.");
            println!("In a manymux session it also tells etd here what Pi does as it happens, and gives Pi the prompts,");
            println!("the stops and the answers that you send from your own devices.");
            println!(
                "It writes only {}, and talks only to etd's socket {}.\n",
                own.join("live/<pid>.json").display(),
                own.join("etd.sock").display()
            );
            println!("{EXTENSION}");
            println!("File: {}\nInstall it: etd agents setup pi --write\nRemove it: etd agents setup pi --undo", file.display());
        }
        Some("--write") => {
            if theirs {
                bail!("{} is not etd's: it stays as it is", file.display());
            }
            fs::create_dir_all(file.parent().context("a folder")?)?;
            fs::write(&file, EXTENSION).with_context(|| format!("writing {}", file.display()))?;
            println!("Installed {}. New Pi sessions report to etd; a running one after /reload.", file.display());
        }
        Some("--undo") => {
            if theirs {
                bail!("{} is not etd's: it stays as it is", file.display());
            }
            match fs::remove_file(&file) {
                Ok(()) => println!("Removed {}. A running Pi keeps it until it quits or /reload.", file.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => println!("Not installed: {}", file.display()),
                Err(e) => return Err(e).with_context(|| format!("removing {}", file.display())),
            }
        }
        Some(other) => bail!("etd agents setup pi [--write|--undo], not {other}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn env_at(home: &Path) -> Env {
        [("HOME".to_string(), home.display().to_string())].into()
    }

    #[test]
    fn setup_shows_installs_and_removes_only_its_own_file() {
        let home = tempfile::tempdir().unwrap();
        let env = env_at(home.path());
        let file = home.path().join(".pi/agent/extensions/etd.ts");
        setup(None, &env).unwrap();
        assert!(!file.exists() && !installed(&env), "a preview writes nothing");
        setup(Some("--write"), &env).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), EXTENSION);
        assert!(installed(&env));
        // Nothing else of Pi's.
        let all: Vec<_> = walk(&home.path().join(".pi"));
        assert_eq!(all, std::slice::from_ref(&file));
        setup(Some("--undo"), &env).unwrap();
        assert!(!file.exists() && !installed(&env));
        setup(Some("--undo"), &env).unwrap();
        fs::write(&file, "// the owner's own\n").unwrap();
        assert!(setup(Some("--write"), &env).is_err() && setup(Some("--undo"), &env).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "// the owner's own\n");
        assert!(setup(Some("--force"), &env).is_err());
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(walk(&path));
            } else {
                files.push(path);
            }
        }
        files
    }

    /// A Pi home with a session file, as Pi 1.12.0 writes it.
    struct Home {
        _dir: tempfile::TempDir,
        pi: Pi,
        live: PathBuf,
        file: PathBuf,
    }

    const ID: &str = "01a2b58a-3c7f-76da-a73d-043ee4c1e37e";

    fn home() -> Home {
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        let folder = agent.join("sessions/--w--");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join(format!("2026-12-27T03-27-45-279Z_{ID}.jsonl"));
        fs::write(&file, format!("{{\"type\":\"session\",\"version\":3,\"id\":\"{ID}\",\"timestamp\":\"t\",\"cwd\":\"/w\"}}\n")).unwrap();
        let live = agent.join("etd/live");
        fs::create_dir_all(&live).unwrap();
        Home { pi: Pi::at(agent.clone(), agent.join("sessions")), _dir: dir, live, file }
    }

    /// Which process it is does not matter to `check`.
    fn me() -> Process {
        Process { pid: std::process::id(), parent: 0, started: 0, cwd: "/".into() }
    }

    fn registration(pid: u32, started: u64, file: &Path, leaf: Option<&str>) -> Registration {
        Registration {
            etd: 1,
            pid,
            started,
            session_id: Some(ID.into()),
            session_file: Some(file.display().to_string()),
            leaf: leaf.map(String::from),
            cwd: "/w".into(),
            updated: 0,
        }
    }

    #[test]
    fn a_registration_holds_only_for_pis_own_session_file() {
        let home = home();
        let me = me();
        let good = home.pi.check(registration(me.pid, me.started, &home.file, Some("a1")));
        assert_eq!((good.transcript.as_deref(), good.missing.len()), (Some(home.file.canonicalize().unwrap().as_path()), 0));
        // `--no-session`: no history, and no file to record.
        let ephemeral = home.pi.check(Registration { session_file: None, ..registration(me.pid, me.started, &home.file, None) });
        assert_eq!((ephemeral.transcript, ephemeral.missing), (None, vec!["transcript".to_string(), "branch".into()]));
        // Outside Pi's sessions, another id in the header, another name.
        let outside = home.live.join(format!("x_{ID}.jsonl"));
        fs::copy(&home.file, &outside).unwrap();
        let other = home.file.with_file_name("2026_other.jsonl");
        fs::write(&other, "{\"type\":\"session\",\"id\":\"other\"}\n").unwrap();
        for file in [outside, other, home.file.with_file_name("missing.jsonl")] {
            assert_eq!(home.pi.check(registration(me.pid, me.started, &file, Some("a1"))).transcript, None, "{}", file.display());
        }
        let unnamed = Registration { session_id: Some("../x".into()), ..registration(me.pid, me.started, &home.file, Some("a1")) };
        assert_eq!(home.pi.check(unnamed).transcript, None);
    }

    #[test]
    fn only_a_file_of_ones_own_named_after_its_process() {
        let home = home();
        let write = |name: &str, registration: &Registration, mode: u32| {
            let path = home.live.join(name);
            let json = serde_json::json!({
                "etd": registration.etd, "pid": registration.pid, "started": registration.started,
                "session_id": registration.session_id, "session_file": registration.session_file, "leaf": registration.leaf, "cwd": "/w"
            });
            fs::write(&path, json.to_string()).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let one = registration(4242, 1, &home.file, None);
        assert!(own_file(&write("4242.json", &one, 0o600)).is_some());
        assert!(own_file(&write("4243.json", &one, 0o600)).is_none(), "another process's name");
        assert!(own_file(&write("4242.json", &one, 0o666)).is_none(), "others can write it");
        assert!(own_file(&write("4242.json", &Registration { etd: 2, ..one.clone() }, 0o600)).is_none(), "a later format");
        let link = home.live.join("4244.json");
        std::os::unix::fs::symlink(home.live.join("4242.json"), &link).unwrap();
        assert!(own_file(&link).is_none());
    }

    /// A process named `pi`, as Pi 1.12.0 names itself. It waits on its stdin,
    /// so it ends with the test. Not a copy of `sleep`: NixOS has no
    /// /bin/sleep, and there `sleep` is one program with many names.
    /// And macOS kills a copy of its own programs outside their folder, up to
    /// 0.1 s after the start: a test then loses its Pi halfway (Board #377).
    fn run_pi(cwd: &Path) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let mut pi = std::process::Command::new("bash");
        pi.arg0("pi").args(["-c", "read _"]).stdin(std::process::Stdio::piped());
        pi.current_dir(cwd).spawn().unwrap()
    }

    fn register(home: &Home, process: &Process, file: &Path, session_id: &str, started: u64) -> PathBuf {
        let path = home.live.join(format!("{}.json", process.pid));
        let json = serde_json::json!({"etd": 1, "pid": process.pid, "started": started, "session_id": session_id,
            "session_file": file, "leaf": "a1", "cwd": process.cwd, "reason": "startup"});
        fs::write(&path, json.to_string()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    #[test]
    fn two_pis_in_one_folder_each_with_its_own_session() {
        let mut home = home();
        let folder = tempfile::tempdir().unwrap();
        let mut children = [run_pi(folder.path()), run_pi(folder.path())];
        let pids: Vec<u32> = children.iter().map(|c| c.id()).collect();
        let started = std::time::Instant::now();
        let found = loop {
            let found: Vec<Process> = processes::running("pi").into_iter().filter(|p| pids.contains(&p.pid)).collect();
            if found.len() == 2 {
                break found;
            }
            assert!(started.elapsed().as_secs() < 20, "the two are not found");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let other = "01a2b58a-0000-76da-a73d-043ee4c1e37f";
        let second = home.file.with_file_name(format!("2026-12-27T03-30-00-000Z_{other}.jsonl"));
        fs::write(&second, format!("{{\"type\":\"session\",\"version\":3,\"id\":\"{other}\",\"cwd\":\"/w\"}}\n")).unwrap();
        register(&home, &found[0], &home.file, ID, found[0].started);
        register(&home, &found[1], &second, other, found[1].started);
        let mut live = home.pi.live();
        live.sort_by_key(|l| l.pid);
        let mut wanted = [
            (found[0].pid, ID.to_string(), home.file.canonicalize().unwrap()),
            (found[1].pid, other.into(), second.canonicalize().unwrap()),
        ];
        wanted.sort();
        assert_eq!(live.iter().map(|l| (l.pid, l.session_id.clone(), l.transcript.clone())).collect::<Vec<_>>(), wanted);
        assert!(live.iter().all(|l| l.agent == "pi"));

        // The pid of one is another process's now: its file says another start.
        let reused = register(&home, &found[0], &home.file, ID, found[0].started + 60);
        let left: Vec<u32> = home.pi.registered().iter().map(|r| r.pid).collect();
        assert_eq!((left, reused.exists()), (vec![found[1].pid], false));
        for child in &mut children {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert!(home.pi.registered().is_empty());
        assert_eq!(fs::read_dir(&home.live).unwrap().count(), 0, "gone with their processes");
    }

    #[test]
    fn a_stale_registration_goes() {
        let home = home();
        let path = home.live.join("999999.json");
        let gone = registration(999_999, 1, &home.file, Some("a1"));
        fs::write(
            &path,
            serde_json::to_string(
                &serde_json::json!({"etd":1,"pid":gone.pid,"started":1,"session_id":ID,"session_file":home.file,"leaf":"a1"}),
            )
            .unwrap(),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        // This test's process runs, but it is not Pi: its pid is not one.
        let mine = home.live.join(format!("{}.json", std::process::id()));
        fs::write(
            &mine,
            serde_json::json!({"etd":1,"pid":std::process::id(),"started":1,"session_id":ID,"session_file":home.file}).to_string(),
        )
        .unwrap();
        fs::set_permissions(&mine, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(home.pi.registered().is_empty());
        assert!(!path.exists() && !mine.exists());
    }

    #[test]
    fn a_branch_from_the_tail_or_from_farther_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let entry = |id: &str, parent: &str, text: &str| {
            format!(
                r#"{{"type":"message","id":"{id}","parentId":"{parent}","timestamp":"t","message":{{"role":"user","content":"{text}"}}}}"#
            )
        };
        let padding = "x".repeat(400);
        let lines = [entry("a", "", "first"), entry("b", "a", &padding), entry("c", "b", "sibling"), entry("d", "b", "selected")];
        fs::write(&path, lines.join("\n") + "\n").unwrap();
        let texts = |lines: Vec<u8>| jsonl::events("pi", &lines).iter().map(|e| e.text()).collect::<Vec<_>>();
        assert_eq!(texts(branch_tail(&path, "d", 120).unwrap()), ["selected"]);
        // `a` is before the tail: read from farther back.
        assert_eq!(texts(branch_tail(&path, "a", 120).unwrap()), ["first"]);
        assert_eq!(texts(branch_tail(&path, "c", 1 << 20).unwrap()), ["first", padding.as_str(), "sibling"]);
    }

    /// After `/tree` with no new line, Pi is at another entry than its last
    /// line's. While it writes, the extension still says the entry of the
    /// turn before.
    #[test]
    fn pi_is_elsewhere_only_after_tree_with_no_new_line() {
        use std::io::Write;
        let mut home = home();
        let entry = |id: &str, parent: &str| {
            format!(r#"{{"type":"message","id":"{id}","parentId":"{parent}","message":{{"role":"user","content":"x"}}}}"#)
        };
        let written = |path: &Path| fs::metadata(path).unwrap().modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        let mut file = fs::OpenOptions::new().append(true).open(&home.file).unwrap();
        writeln!(file, "{}\n{}", entry("a1", ""), entry("b1", "a1")).unwrap();
        let (path, at) = (home.file.clone(), written(&home.file));
        assert!(!home.pi.elsewhere(&path, "b1", at), "at its last line");
        assert!(home.pi.elsewhere(&path, "a1", at), "/tree");
        assert!(!home.pi.elsewhere(&path, "a1", at - 1), "the file is newer: Pi wrote b1 after it said a1");
        writeln!(file, "{}", entry("c1", "a1")).unwrap();
        let at = written(&path);
        assert!(!home.pi.elsewhere(&path, "c1", at), "a new line: its last line's again");
        assert!(home.pi.elsewhere(&path, "b1", at));
    }
}
