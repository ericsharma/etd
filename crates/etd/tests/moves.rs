//! `etd move` between two etds, "alpha" and "beta" (Board #120).
//!
//! Isolation: each machine has its own home, etd state, manymux node (on a
//! socket of its own) and a stand-in for `claude`, a script that keeps the
//! files Claude Code keeps: `sessions/<pid>.json` and the transcript. The
//! environment is built from nothing, so no real session is reached.
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::time::Duration;

use et_proto::network::Kind;
use et_proto::ALPN;
use etd::config::{self, Paths};
use etd::{local, network, pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr};

#[path = "../src/testing.rs"]
mod testing;

const ID: &str = "14bbbb56-d376-4aeb-868a-1e3b09abb04e";
const COPY: &str = "2e178e16-da5b-45d8-b068-0e8a5df28d68";

/// `$HOME/org`: the account. `$HOME/broken`: claude ends at once.
/// `$HOME/slow`: a copy is written, and claude ends when that file is gone.
/// `$HOME/nologin`: nobody is logged in.
const CLAUDE: &str = r#"
org=$(cat "$HOME/org")
if [ "$1" = auth ] && [ -e "$HOME/nologin" ]; then echo '{"loggedIn": false}'; exit 0; fi
if [ "$1" = auth ]; then echo "{\"loggedIn\": true, \"orgId\": \"$org\"}"; exit 0; fi
[ -e "$HOME/broken" ] && exit 1
id=; fork=; prompt=; print=; status=idle
while [ $# -gt 0 ]; do
  case "$1" in
    --resume|--session-id) id=$2; shift;;
    --fork-session) fork=1;;
    -p) print=1;;
    --output-format) shift;;
    --model) shift;;
    *) prompt=$1;;
  esac
  shift
done
cwd=$(pwd -P)
folder="$HOME/.claude/projects/$(printf %s "$cwd" | sed 's/[^A-Za-z0-9]/-/g')"
mkdir -p "$folder" "$HOME/.claude/sessions"
# As Claude Code: a session of another account asks a person first, in a terminal.
owner=$(sed -n 's/.*"organizationUuid":"\([^"]*\)".*/\1/p' "$folder/$id.jsonl" 2>/dev/null | tail -1)
if [ -n "$owner" ] && [ "$owner" != "$org" ] && [ -z "$print" ]; then status=waiting; prompt=; org=$owner; fork=; fi
if [ -n "$fork" ]; then cp "$folder/$id.jsonl" "$folder/COPY.jsonl" || exit 1; id=COPY; fi
file="$folder/$id.jsonl"
echo "{\"type\":\"session-owner\",\"organizationUuid\":\"$org\"}" >> "$file"
if [ -n "$prompt" ]; then
  echo "{\"type\":\"user\",\"message\":{\"content\":\"$prompt\"},\"cwd\":\"$cwd\"}" >> "$file"
  echo "{\"type\":\"assistant\",\"message\":{},\"cwd\":\"$cwd\"}" >> "$file"
fi
if [ -n "$print" ]; then
  echo $$ > "$HOME/copied"
  while [ -e "$HOME/slow" ]; do sleep 0.1; done
  echo "{\"type\":\"result\",\"is_error\":false,\"result\":\"ready\",\"session_id\":\"$id\"}"
  exit 0
fi
me="$HOME/.claude/sessions/$$.json"
trap 'rm -f "$me"; exit 0' HUP TERM
echo "{\"pid\":$$,\"sessionId\":\"$id\",\"cwd\":\"$cwd\",\"status\":\"$status\"}" > "$me"
while :; do sleep 0.2; done
"#;

fn real_mm() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join("mm")).find(|p| p.is_file())
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

struct Machine {
    home: PathBuf,
    env: etd::tmux::Env,
    endpoint: Endpoint,
    paths: Paths,
    node: Child,
    _router: iroh::protocol::Router,
    _socket: tokio::task::JoinHandle<()>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = self.node.kill();
        let _ = self.node.wait();
    }
}

impl Machine {
    async fn start(mm: &Path, dir: &Path, book: &MemoryLookup, name: &str) -> Self {
        let dir = dir.canonicalize().unwrap().join(name);
        let (bin, home, state) = (dir.join("bin"), dir.join("home"), dir.join("etd"));
        for d in [&bin, &home, &state] {
            std::fs::create_dir_all(d).unwrap();
        }
        let socket = dir.join("mm.sock");
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        testing::script(&bin, "mm", &format!("exec '{}' --socket '{}' \"$@\"", mm.display(), socket.display()));
        testing::script(&bin, "etd", &format!("exec '{}' \"$@\"", env!("CARGO_BIN_EXE_etd")));
        testing::script(&bin, "claude", &CLAUDE.replace("COPY", COPY));
        // The login shell: this environment, whatever /etc/profile says.
        let exports = format!("export PATH='{path}' HOME='{}'; unset CLAUDE_CONFIG_DIR", home.display());
        testing::script(&bin, "shell", &format!("{exports}\nexec /bin/sh -c \"$2\""));
        let env: etd::tmux::Env = [
            ("PATH", path),
            ("HOME", home.display().to_string()),
            ("SHELL", bin.join("shell").display().to_string()),
            ("ETD_HOME", state.display().to_string()),
            ("ETD_MM_SOCKET", socket.display().to_string()),
            ("MM_CONFIG_DIR", dir.join("mm").display().to_string()),
            ("MM_SSH", "false".into()),
            ("XDG_STATE_HOME", dir.join("state").display().to_string()),
            ("XDG_CONFIG_HOME", dir.join("config").display().to_string()),
            ("GIT_CONFIG_GLOBAL", "/dev/null".into()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        std::fs::write(home.join("org"), format!("org-{name}")).unwrap();
        std::fs::write(home.join(".claude.json"), "{}").unwrap();
        let node = Command::new(bin.join("mm")).args(["daemon", "--no-notify"]).env_clear().envs(&env).spawn().unwrap();
        until("the test node", || socket.exists()).await;

        let paths = Paths::at(state);
        let key = config::load_or_create_key(&paths.key()).unwrap();
        let endpoint = Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .alpns(vec![ALPN.to_vec()])
            .address_lookup(book.clone())
            .bind()
            .await
            .unwrap();
        book.add_endpoint_info(addr(&endpoint));
        network::ensure(&paths, endpoint.id(), name).unwrap();
        let state = server::State::new(paths.clone(), env.clone());
        let router = server::serve(endpoint.clone(), state.clone());
        let socket = local::spawn(endpoint.clone(), paths.clone(), state.connections().clone());
        Self { home, env, endpoint, paths, node, _router: router, _socket: socket }
    }

    async fn run(&self, program: &str, args: &[&str]) -> Output {
        let program = Path::new(&self.env["ETD_HOME"]).with_file_name("bin").join(program);
        let run = tokio::process::Command::new(program).args(args).env_clear().envs(&self.env).current_dir(&self.home).output();
        tokio::time::timeout(Duration::from_secs(90), run).await.expect("ends in 90 s").unwrap()
    }

    /// `etd` as the agent in the manymux session `session` runs it.
    async fn run_as(&self, session: &str, args: &[&str]) -> Output {
        let name = format!("MM_SESSION={session}");
        let words = [&["CLAUDECODE=1", &name, "etd"], args].concat();
        let run = tokio::process::Command::new("env").args(words).env_clear().envs(&self.env).current_dir(&self.home).output();
        tokio::time::timeout(Duration::from_secs(30), run).await.expect("ends in 30 s").unwrap()
    }

    /// The (pid, session id) of each live claude here.
    fn claudes(&self) -> Vec<(u32, String)> {
        use etd::logbook::claude::{Claude, Reader};
        Claude::at(self.home.join(".claude")).live().into_iter().map(|l| (l.pid, l.session_id)).collect()
    }

    async fn sessions(&self) -> Vec<String> {
        etd::mm::sessions(&self.env).await.unwrap().into_iter().map(|(name, _)| name).collect()
    }
}

fn addr(endpoint: &Endpoint) -> EndpointAddr {
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..200 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{what}: not in 10 s");
}

/// alpha has claude in session `fix`, in ~/proj on branch `feature`: a commit
/// that origin does not have, a staged and an unstaged change, new files.
async fn machines(dir: &Path, beta_has_it: bool) -> Option<(Machine, Machine)> {
    let Some(mm) = real_mm() else {
        eprintln!("skipped: no `mm` on PATH");
        return None;
    };
    let book = MemoryLookup::new();
    let alpha = Machine::start(&mm, dir, &book, "alpha").await;
    let beta = Machine::start(&mm, dir, &book, "beta").await;
    let url = pair::invite_url(&alpha.paths, &addr(&alpha.endpoint), "alpha", Kind::Machine).unwrap();
    network::join(&beta.endpoint, &beta.paths, &url, "beta").await.unwrap();

    let (origin, repo) = (dir.join("origin.git"), alpha.home.join("proj"));
    git(dir, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
    git(dir, &["clone", "-q", origin.to_str().unwrap(), repo.to_str().unwrap()]);
    git(&repo, &["checkout", "-q", "-B", "main"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    std::fs::write(repo.join("b.txt"), "one\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "secret\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "first"]);
    git(&repo, &["push", "-q", "origin", "main"]);
    if beta_has_it {
        git(dir, &["clone", "-q", origin.to_str().unwrap(), beta.home.join("proj").to_str().unwrap()]);
    }
    git(&repo, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(repo.join("c.txt"), "committed\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "not pushed"]);
    std::fs::write(repo.join("a.txt"), "staged\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    std::fs::write(repo.join("b.txt"), "unstaged\n").unwrap();
    std::fs::create_dir(repo.join("sub")).unwrap();
    std::fs::write(repo.join("sub/new file.bin"), [0u8, 159, 146, 150]).unwrap();
    testing::script(&repo, "run.sh", "true");
    std::fs::write(repo.join("secret"), "stays\n").unwrap();

    let line = format!("cd '{}' && exec claude --session-id {ID} --model opus hello", repo.display());
    let out = alpha.run("mm", &["new", "-d", "-n", "fix", "local", &alpha.env["SHELL"], "-lc", &line]).await;
    assert!(out.status.success(), "{out:?}");
    until("claude on alpha", || alpha.claudes().len() == 1).await;
    Some((alpha, beta))
}

/// What a move left on its target. The folder that arrives holds the
/// conversation: it is never among the files that `etd files` lists.
fn left_of_the_transfer(m: &Machine) -> Vec<String> {
    assert!(!m.home.join("etd-downloads").exists() && !m.paths.deliveries().exists(), "it went to the downloads");
    let moves = std::fs::read_dir(m.paths.state.join("moves")).into_iter().flatten().flatten();
    moves.map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("move-") || n.starts_with("out-")).collect()
}

fn said(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_moves_with_its_branch_its_changes_and_its_new_files() {
    let dir = tempfile::tempdir().unwrap();
    let Some((alpha, beta)) = machines(dir.path(), true).await else { return };
    let repo = alpha.home.join("proj");
    // Names that look like options of tar, and files of the conversation
    // that others can read (Board #243).
    std::fs::write(repo.join("-v"), "v").unwrap();
    std::fs::write(repo.join("--checkpoint=1"), "c").unwrap();
    let folder_of = |dir: &Path| dir.display().to_string().replace(|c: char| !c.is_ascii_alphanumeric(), "-");
    let subagents = alpha.home.join(format!(".claude/projects/{}/{ID}/subagents", folder_of(&repo)));
    std::fs::create_dir_all(&subagents).unwrap();
    std::fs::write(subagents.join("a.jsonl"), "{}\n").unwrap();
    let before = git(&repo, &["status", "--porcelain"]);

    // alpha keeps the Board, and fix does task 1.
    for m in [&alpha, &beta] {
        std::fs::write(m.paths.logbook_status(), r#"{"archives":["alpha"]}"#).unwrap();
    }
    for words in [&["task", "add", "a task", "--for", "anyone"][..], &["task", "claim", "1"]] {
        let out = alpha.run_as("fix", words).await;
        assert!(out.status.success(), "{}", said(&out));
    }

    // Asked on beta: any machine may ask.
    let out = beta.run("etd", &["move", "alpha/fix", "beta"]).await;
    assert!(out.status.success(), "{}", said(&out));

    let tree = beta.home.join("proj-fix");
    assert_eq!(git(&tree, &["symbolic-ref", "--short", "HEAD"]), "feature\n");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), git(&repo, &["rev-parse", "HEAD"]));
    assert_eq!(git(&tree, &["status", "--porcelain"]), before, "staged, unstaged and new, as on alpha");
    assert_eq!(std::fs::read_to_string(tree.join("a.txt")).unwrap(), "staged\n");
    assert_eq!(std::fs::read_to_string(tree.join("b.txt")).unwrap(), "unstaged\n");
    assert_eq!(std::fs::read(tree.join("sub/new file.bin")).unwrap(), [0u8, 159, 146, 150]);
    assert!(Command::new(tree.join("run.sh")).status().unwrap().success(), "still executable");
    assert!(!tree.join("secret").exists(), "git ignores it: it stays");

    // Another account there: a copy of the conversation, which knows alpha's.
    assert!(said(&out).contains("another Claude account"), "{}", said(&out));
    let claudes = beta.claudes();
    assert_eq!(claudes.iter().map(|c| c.1.as_str()).collect::<Vec<_>>(), [COPY]);
    let folder = beta.home.join(".claude/projects").join(folder_of(&tree));
    let text = std::fs::read_to_string(folder.join(format!("{COPY}.jsonl"))).unwrap();
    for name in [format!("{ID}.jsonl"), ID.to_string(), format!("{ID}/subagents"), format!("{ID}/subagents/a.jsonl")] {
        let mode = std::fs::metadata(folder.join(&name)).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{name}: {mode:o}");
    }
    assert!(text.contains(r#""content":"hello""#) && !text.contains(&format!(r#""cwd":"{}""#, repo.display())), "{text}");
    assert_eq!((beta.sessions().await, alpha.sessions().await), (vec!["fix".to_string()], vec![]));
    assert!(alpha.claudes().is_empty());
    // Its task follows it.
    let task = said(&beta.run("etd", &["task", "show", "1", "--json"]).await);
    assert!(task.contains(r#""by": "beta/fix""#) && task.contains("given to beta/fix"), "{task}\n{}", said(&out));
    // alpha keeps its files; nothing is left of the transfer.
    assert_eq!(git(&repo, &["status", "--porcelain"]), before);
    assert_eq!(left_of_the_transfer(&beta), Vec::<String>::new());

    // Back again, now the same account: the same conversation. alpha has the
    // branch checked out in ~/proj, so its commits come with no branch.
    std::fs::write(alpha.home.join("org"), "org-beta").unwrap();
    let out = alpha.run("etd", &["move", "beta/fix", "alpha"]).await;
    assert!(out.status.success(), "{}", said(&out));
    assert!(said(&out).contains("feature is checked out in another folder"), "{}", said(&out));
    assert_eq!(alpha.claudes().iter().map(|c| c.1.as_str()).collect::<Vec<_>>(), [COPY]);
    let back = alpha.home.join("proj-fix");
    assert_eq!(git(&back, &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD\n");
    assert_eq!(git(&back, &["status", "--porcelain"]), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_without_the_repository_refuses_and_the_source_still_runs() {
    let dir = tempfile::tempdir().unwrap();
    let Some((alpha, beta)) = machines(dir.path(), false).await else { return };
    let claudes = alpha.claudes();
    let out = alpha.run("etd", &["move", "fix", "beta"]).await;
    assert!(!out.status.success() && said(&out).contains("no repository ~/proj there"), "{}", said(&out));
    assert_eq!(alpha.claudes(), claudes, "the same process: it never stopped");
    assert!(beta.claudes().is_empty() && beta.sessions().await.is_empty());

    // Board #270: what is no move says so to a script too.
    let progress = |out: &Output| said(out).contains(r#""state":"failed""#);
    let out = alpha.run("etd", &["move", "--status", "fix"]).await;
    assert!(out.status.success() && progress(&out), "{}", said(&out));
    std::fs::copy(alpha.paths.state.join("moves/fix.json"), alpha.paths.state.join("fix.json")).unwrap();
    for words in
        [&["--status", "../fix"][..], &["--status", "alpha/../fix"], &["--status"], &["fix"], &["fix", "beta", "now"], &["--now", "fix"]]
    {
        let out = alpha.run("etd", &[&["move"], words].concat()).await;
        assert!(!out.status.success() && !progress(&out), "{words:?}: {}", said(&out));
    }
    let out = alpha.run("etd", &["move", "--help"]).await;
    assert!(out.status.success() && said(&out).contains("usage:"), "{}", said(&out));
}

/// Board #270: `Exec` ends a step past its time with SIGTERM. What the step
/// started ends too, and the copy that claude was making goes.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_that_is_stopped_leaves_no_claude_and_no_copy() {
    let dir = tempfile::tempdir().unwrap();
    let Some((alpha, beta)) = machines(dir.path(), true).await else { return };
    let (folder, _) = arrive(&alpha, &beta, "d1", 0);
    let out = beta.run("etd", &["move-in", "take", "d1", folder.to_str().unwrap()]).await;
    assert!(out.status.success(), "{}", said(&out));
    std::fs::write(beta.home.join("slow"), "").unwrap();
    let etd = Path::new(&beta.env["ETD_HOME"]).with_file_name("bin").join("etd");
    let mut start = tokio::process::Command::new(etd);
    start.args(["move-in", "start", "d1"]).env_clear().envs(&beta.env).stderr(std::process::Stdio::piped());
    let start = start.spawn().unwrap();
    let copied = beta.home.join("copied");
    until("the copy", || std::fs::read_to_string(&copied).is_ok_and(|p| p.ends_with('\n'))).await;
    let claude: i32 = std::fs::read_to_string(&copied).unwrap().trim().parse().unwrap();
    let copies = || conversations(&beta).iter().filter(|f| f.ends_with(format!("{COPY}.jsonl"))).count();
    assert_eq!(copies(), 1);
    unsafe { libc::kill(start.id().unwrap() as i32, libc::SIGTERM) };
    let out = tokio::time::timeout(Duration::from_secs(5), start.wait_with_output()).await.expect("ends before Exec's SIGKILL").unwrap();
    assert!(!out.status.success() && said(&out).contains("stopped"), "{}", said(&out));
    until("claude ends", || unsafe { libc::kill(claude, 0) } != 0).await;
    assert_eq!(copies(), 0);
    let out = beta.run("etd", &["move-in", "undo", "d1"]).await;
    assert!(out.status.success() && conversations(&beta).is_empty(), "{}", said(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn when_claude_does_not_start_there_the_source_starts_again() {
    let dir = tempfile::tempdir().unwrap();
    let Some((alpha, beta)) = machines(dir.path(), true).await else { return };
    // Logged in, but it ends at once when it should run.
    std::fs::write(beta.home.join("broken"), "").unwrap();
    let first = alpha.claudes();
    let out = alpha.run("etd", &["move", "fix", "beta"]).await;
    assert!(!out.status.success() && said(&out).contains("fix runs on alpha again"), "{}", said(&out));
    until("claude on alpha again", || alpha.claudes().len() == 1).await;
    let again = alpha.claudes();
    assert_eq!(again[0].1, ID, "the same conversation");
    assert_ne!(again[0].0, first[0].0, "a new process");
    // Nothing of the move is left on beta.
    let proj = beta.home.join("proj");
    assert!(!beta.home.join("proj-fix").exists());
    assert_eq!(git(&proj, &["for-each-ref", "--format=%(refname)", "refs/heads", "refs/etd-move"]), "refs/heads/main\n");
    assert!(beta.sessions().await.is_empty());
    assert_eq!(left_of_the_transfer(&beta), Vec::<String>::new());
}

/// Board #148: claude answers on beta, and the link loses that answer. The
/// conversation runs on beta only, and the move is made.
#[tokio::test(flavor = "multi_thread")]
async fn when_the_last_answer_is_lost_the_session_does_not_run_twice() {
    let dir = tempfile::tempdir().unwrap();
    let Some((alpha, beta)) = machines(dir.path(), true).await else { return };
    let bin = Path::new(&beta.env["ETD_HOME"]).with_file_name("bin");
    let etd = env!("CARGO_BIN_EXE_etd");
    let body = format!(
        "[ \"$1 $2\" = 'move-in running' ] || exec '{etd}' \"$@\"\nout=$('{etd}' \"$@\") || exit 1\ncase \"$out\" in *true*) echo 'link lost'; exit 1;; esac\necho \"$out\""
    );
    testing::script(&bin, "etd", &body);
    let out = alpha.run("etd", &["move", "fix", "beta"]).await;
    assert!(out.status.success(), "{}", said(&out));
    assert!(alpha.claudes().is_empty() && alpha.sessions().await.is_empty(), "not started again on alpha");
    assert_eq!((beta.claudes().len(), beta.sessions().await), (1, vec!["fix".to_string()]));
    let moves = beta.paths.state.join("moves");
    let left: Vec<_> = std::fs::read_dir(&moves).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(!left.iter().any(|n| n.to_string_lossy().starts_with("in-")), "beta forgot the move: {left:?}");
}

/// What `alpha` sends for a move `id` of `fix`, as it arrives on beta:
/// nothing but the conversation, and `size` bytes as the source counted them.
fn arrive(alpha: &Machine, beta: &Machine, id: &str, size: u64) -> (PathBuf, String) {
    let folder = beta.paths.state.join("moves").join(format!("move-{id}"));
    std::fs::create_dir_all(&folder).unwrap();
    let tip = git(&beta.home.join("proj"), &["rev-parse", "HEAD"]).trim().to_string();
    let work = serde_json::json!({
        "id": id, "from": "alpha", "session": "fix", "project": "proj", "claude_session": ID, "org": "org-alpha",
        "root": alpha.home.join("proj"), "inside": "", "branch": "feature", "tip": tip, "base": [tip], "bundle": false,
        "flags": [], "size": size,
    })
    .to_string();
    std::fs::write(folder.join("work.json"), &work).unwrap();
    std::fs::write(folder.join("staged.patch"), "").unwrap();
    std::fs::write(folder.join("unstaged.patch"), "").unwrap();
    std::fs::write(folder.join("transcript.jsonl"), "{\"type\":\"session-owner\",\"organizationUuid\":\"org-alpha\"}\n").unwrap();
    (folder, work)
}

fn conversations(m: &Machine) -> Vec<PathBuf> {
    let folders = std::fs::read_dir(m.home.join(".claude/projects")).into_iter().flatten().flatten();
    folders.flat_map(|d| std::fs::read_dir(d.path()).unwrap().flatten()).map(|f| f.path()).collect()
}

/// Board #262: the link drops while beta makes the copy, and alpha takes the
/// move back. `start` goes on on beta, and must not start claude there.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_was_taken_back_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let Some((alpha, beta)) = machines(dir.path(), true).await else { return };
    let (slow, copied) = (beta.home.join("slow"), beta.home.join("copied"));
    // With `undo` only: a source from before `end`.
    for (id, steps) in [("a1", &["end"][..]), ("a2", &["undo"]), ("a3", &["end", "undo"])] {
        let (folder, _) = arrive(&alpha, &beta, id, 0);
        let out = beta.run("etd", &["move-in", "take", id, folder.to_str().unwrap()]).await;
        assert!(out.status.success(), "{}", said(&out));
        std::fs::write(&slow, "").unwrap();
        let _ = std::fs::remove_file(&copied);
        let take_back = async {
            until("the copy", || copied.exists()).await;
            for step in steps {
                let out = beta.run("etd", &["move-in", step, id]).await;
                assert!(out.status.success() && said(&out).contains(r#"{"runs":false}"#), "{step}: {}", said(&out));
            }
            std::fs::remove_file(&slow).unwrap();
        };
        let words = ["move-in", "start", id];
        let (out, ()) = tokio::join!(beta.run("etd", &words), take_back);
        assert!(!out.status.success() && said(&out).contains("taken back"), "{steps:?}: {}", said(&out));
        assert!(beta.sessions().await.is_empty() && beta.claudes().is_empty(), "{steps:?}: it runs on beta");
        assert!(!conversations(&beta).iter().any(|f| f.ends_with(format!("{COPY}.jsonl"))), "{steps:?}: the copy is left");
        // Nor does a start that comes late, or a second one.
        let out = beta.run("etd", &["move-in", "start", id]).await;
        assert!(!out.status.success() && beta.sessions().await.is_empty(), "{steps:?}: {}", said(&out));

        let out = beta.run("etd", &["move-in", "undo", id]).await;
        assert!(out.status.success(), "{}", said(&out));
        assert!(!beta.home.join("proj-fix").exists() && conversations(&beta).is_empty(), "{steps:?}: {:?}", conversations(&beta));
        let left: Vec<_> = std::fs::read_dir(beta.paths.state.join("moves")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(left.is_empty(), "{steps:?}: {left:?}");
    }
}

/// Board #262: `running` sees claude's answer while `end` ends the session.
/// Whoever is first wins, and `running` does not write over an `end`.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_does_not_undo_an_end() {
    let dir = tempfile::tempdir().unwrap();
    let Some((alpha, beta)) = machines(dir.path(), true).await else { return };
    let (folder, _) = arrive(&alpha, &beta, "b1", 0);
    for words in [&["take", "b1", folder.to_str().unwrap()][..], &["start", "b1"]] {
        let out = beta.run("etd", &[&["move-in"], words].concat()).await;
        assert!(out.status.success(), "{}", said(&out));
    }
    let file = beta.paths.state.join("moves/in-b1.json");
    let read = || serde_json::from_slice::<serde_json::Value>(&std::fs::read(&file).unwrap()).unwrap();
    // This test is the `end`.
    let lock = config::FileLock::take(&file).unwrap();
    let ends = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let mut taken = read();
        assert_eq!(taken["runs"], false, "written without the lock");
        taken["cancelled"] = true.into();
        std::fs::write(&file, taken.to_string()).unwrap();
        drop(lock);
    };
    let (out, ()) = tokio::join!(beta.run("etd", &["move-in", "running", "b1"]), ends);
    assert!(!out.status.success() && said(&out).contains("taken back"), "{}", said(&out));
    assert_eq!(read()["runs"], false);
    let out = beta.run("etd", &["move-in", "end", "b1"]).await;
    assert!(said(&out).contains(r#"{"runs":false}"#), "{}", said(&out));
    assert!(beta.sessions().await.is_empty());
}

/// Board #262: when `take` looks at the disk, two of the three parts are on it.
#[tokio::test(flavor = "multi_thread")]
async fn what_arrived_is_not_counted_again() {
    let dir = tempfile::tempdir().unwrap();
    let Some((alpha, beta)) = machines(dir.path(), true).await else { return };
    let (_, free) = et_proto::files::disk(&beta.home).unwrap();
    // Room for two times the size, next to the 2 GiB that stay free.
    let size = free.saturating_sub(2 * 1024 * 1024 * 1024) / 2;
    let (folder, work) = arrive(&alpha, &beta, "c1", size);
    let out = beta.run("etd", &["move-in", "check", &work]).await;
    assert!(!out.status.success() && said(&out).contains("not enough disk"), "before it is sent: {}", said(&out));
    let out = beta.run("etd", &["move-in", "take", "c1", folder.to_str().unwrap()]).await;
    assert!(out.status.success(), "{}", said(&out));
}

/// Board #290: a dry run says all that would stop the move, and stops nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_says_what_stops_a_move_and_stops_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let Some((alpha, beta)) = machines(dir.path(), false).await else { return };
    // A submodule with a new file of its own; beta has no repository and no login.
    let (repo, lib) = (alpha.home.join("proj"), dir.path().join("lib"));
    git(dir.path(), &["init", "-q", lib.to_str().unwrap()]);
    git(&lib, &["commit", "-q", "--allow-empty", "-m", "lib"]);
    git(&repo, &["-c", "protocol.file.allow=always", "submodule", "--quiet", "add", lib.to_str().unwrap(), "lib"]);
    std::fs::write(repo.join("lib/new"), "").unwrap();
    std::fs::write(beta.home.join("nologin"), "").unwrap();
    let claudes = alpha.claudes();

    let out = beta.run("etd", &["move", "--dry-run", "alpha/fix", "beta"]).await;
    let text = said(&out);
    assert!(!out.status.success(), "{text}");
    for problem in
        ["the submodule lib in ", "no repository ~/proj there", "not logged in", "a move would stop before fix does (3 problems)"]
    {
        assert!(text.contains(problem), "{problem}: {text}");
    }
    let out = alpha.run("etd", &["move", "--start", "--dry-run", "fix", "beta"]).await;
    assert!(out.status.success(), "{}", said(&out));
    let plan: etd::moves::Plan = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!plan.ready && plan.lines.iter().any(|l| l == "problem: Claude Code there is not logged in (`claude auth login`)"), "{plan:?}");

    assert_eq!(alpha.claudes(), claudes, "claude still runs");
    assert_eq!(alpha.sessions().await, ["fix"]);
    assert!(!alpha.paths.state.join("moves/fix.json").exists(), "no move started");
    assert_eq!(left_of_the_transfer(&beta), Vec::<String>::new());
}

/// Board #290: the session goes to the checkout of its origin, deeper in the
/// home folder, and not to the folder of the same name.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_goes_to_the_checkout_of_its_origin() {
    let dir = tempfile::tempdir().unwrap();
    let Some((alpha, beta)) = machines(dir.path(), false).await else { return };
    let (origin, address) = (dir.path().join("origin.git"), "https://example.invalid/o/proj.git");
    let by_address = |repo: &Path| {
        git(repo, &["remote", "set-url", "origin", address]);
        git(repo, &["config", &format!("url.{}.insteadOf", origin.display()), address]);
    };
    by_address(&alpha.home.join("proj"));
    let (other, nested) = (beta.home.join("proj"), beta.home.join("work/proj"));
    git(dir.path(), &["init", "-q", other.to_str().unwrap()]);
    git(&other, &["remote", "add", "origin", "https://example.invalid/x/other.git"]);
    std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
    git(dir.path(), &["clone", "-q", origin.to_str().unwrap(), nested.to_str().unwrap()]);
    by_address(&nested);

    let tree = beta.home.join("work/proj-fix");
    let out = beta.run("etd", &["move", "--dry-run", "alpha/fix", "beta"]).await;
    let text = said(&out);
    assert!(out.status.success(), "{text}");
    let lines = [
        format!("beta has the repository in {}", nested.display()),
        format!("beta: a new worktree {} on a new branch feature", tree.display()),
        "beta has another Claude account".into(),
        "would move fix to beta".into(),
    ];
    for line in lines {
        assert!(text.contains(&line), "{line}: {text}");
    }
    assert!(!tree.exists() && alpha.sessions().await == ["fix"], "a dry run");

    let out = beta.run("etd", &["move", "alpha/fix", "beta"]).await;
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), git(&alpha.home.join("proj"), &["rev-parse", "HEAD"]));
    assert_eq!(git(&other, &["worktree", "list"]).lines().count(), 1, "~/proj is not touched");
    assert_eq!(beta.sessions().await, ["fix"]);
}
