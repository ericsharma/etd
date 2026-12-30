//! manymux on this machine: `mm hosts`, `mm agent`, manymux's machine list,
//! and typing into a session (`Typing`). For the app, etd only starts
//! `mm agent` and moves the bytes; itself, it speaks to the node's socket. Other machines are reached through the
//! network (local.rs).
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context};
use manymux::proto::{self as mp, tag, FrameReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::process::Command;

use crate::group::{run_with_group_timeout, GRACE};
use crate::ops::sh_word;
use crate::tmux::{is_executable, Env};

fn command(env: &Env, program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear().envs(env);
    cmd
}

/// `mm` on the login environment's PATH, else where manymux's installer and
/// Homebrew put it. A bash login shell on macOS reads no ~/.bashrc, so its
/// PATH often lacks ~/.local/bin (seen on a new Mac: E.T. had no sessions
/// on its own machine).
pub(crate) fn mm_path(env: &Env) -> Option<PathBuf> {
    let mut places: Vec<PathBuf> = env.get("PATH").map(|p| std::env::split_paths(p).map(|d| d.join("mm")).collect()).unwrap_or_default();
    if let Some(home) = env.get("HOME").map(PathBuf::from).or_else(dirs::home_dir) {
        places.push(home.join(".local/bin/mm"));
    }
    places.extend(["/usr/local/bin/mm".into(), "/opt/homebrew/bin/mm".into()]);
    places.into_iter().find(|p| is_executable(p))
}

fn mm(env: &Env) -> Command {
    match mm_path(env) {
        Some(path) => command(env, &path.to_string_lossy()),
        None => command(env, "mm"),
    }
}

/// Longest `mm hosts`: a node that hangs must not hold etd's answer.
const HOSTS_LIMIT: Duration = Duration::from_secs(10);

/// `mm hosts`: the machines the node here watches (`mm add <host>`).
pub async fn machines(env: &Env) -> anyhow::Result<Vec<String>> {
    let mut cmd = mm(env);
    cmd.arg("hosts").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let output = run_with_group_timeout(&mut cmd, HOSTS_LIMIT, GRACE).await.context("run `mm hosts` (is manymux installed?)")?;
    if !output.status.success() {
        bail!("mm hosts: {}: {}", output.status, String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(host_names(&String::from_utf8_lossy(&output.stdout)))
}

/// The names `mm hosts` printed, one on a line. With no machine it prints a
/// sentence there, and the app showed that as a machine.
fn host_names(printed: &str) -> Vec<String> {
    printed.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("no machines added")).map(String::from).collect()
}

/// Where this machine's node listens: manymux's own path, the same from every
/// login (manymux `config::runtime_dir`). `ETD_MM_SOCKET` moves it, for tests
/// whose `mm` passes its own `--socket`.
pub fn node_socket(env: &Env) -> PathBuf {
    match env.get("ETD_MM_SOCKET") {
        Some(socket) => socket.into(),
        // SAFETY: getuid has no preconditions and cannot fail.
        None => format!("/tmp/manymux-{}/manymux.sock", unsafe { libc::getuid() }).into(),
    }
}

/// A node answers on this machine's socket. `mm agent` starts a node when
/// none does; etd asks this first, so the node stays the user's service's.
pub async fn node_running(env: &Env) -> bool {
    node(env).await.is_ok()
}

/// A connection to the node here, which is one request. `mm agent` is only a
/// pipe to the same socket, but starts a node when none runs; this never does.
pub(crate) async fn node(env: &Env) -> anyhow::Result<(FrameReader<OwnedReadHalf>, OwnedWriteHalf)> {
    let (read, write) = UnixStream::connect(node_socket(env)).await.context("no manymux node yet")?.into_split();
    Ok((FrameReader::new(read), write))
}

/// The sessions of the node here. It answers one request per connection.
pub(crate) async fn list(env: &Env) -> anyhow::Result<Vec<mp::SessionInfo>> {
    let (mut reader, mut write) = node(env).await?;
    mp::write_msg(&mut write, tag::REQUEST, &mp::Request::List).await?;
    match answer(&mut reader).await? {
        mp::Response::Sessions(list) => Ok(list),
        other => bail!("mm list: {other:?}"),
    }
}

/// How long a node's service may take to start again: a node that stops gives
/// its sessions a few seconds to end.
const SERVICE_START: Duration = Duration::from_secs(10);

/// A service runs this machine's node: manymux.service (Nix, `etd install`,
/// `mm service install`), or a launchd agent with manymux in its name.
fn has_service(env: &Env) -> bool {
    let Some(home) = env.get("HOME").map(PathBuf::from) else { return false };
    if cfg!(target_os = "macos") {
        let Ok(agents) = std::fs::read_dir(home.join("Library/LaunchAgents")) else { return false };
        return agents.flatten().any(|f| {
            let name = f.file_name().to_string_lossy().into_owned();
            name.contains("manymux") && name.ends_with(".plist")
        });
    }
    let config = env.get("XDG_CONFIG_HOME").filter(|d| !d.is_empty()).map_or_else(|| home.join(".config"), PathBuf::from);
    [config, "/etc".into()].iter().any(|dir| dir.join("systemd/user/manymux.service").exists())
}

/// Before `mm agent`, which starts a node when none answers. Where a service
/// runs the node, that second node would take the socket and live in etd's
/// service (Board #113), so wait for the service's node instead.
pub async fn wait_for_service(env: &Env) -> anyhow::Result<()> {
    let end = tokio::time::Instant::now() + SERVICE_START;
    while !node_running(env).await {
        if !has_service(env) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= end {
            bail!("the manymux service on this machine does not run (its node does not answer)");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// `mm` is installed (`mm_path`).
pub fn available(env: &Env) -> bool {
    mm_path(env).is_some()
}

pub fn agent_local(env: &Env) -> Command {
    let mut cmd = mm(env);
    cmd.arg("agent");
    cmd
}

/// Longest wait for the node to take what is typed, and for its end.
const TYPE_LIMIT: Duration = Duration::from_secs(5);
/// Enter comes this long after the text, so that the agent's input box takes
/// the line as typed, not as a paste.
pub(crate) const BEFORE_ENTER: Duration = Duration::from_millis(300);

/// Attached to a session on this machine's node, to type into it as a keyboard
/// would. A session's size is the smallest of its attached clients' sizes, so
/// attaching at the size it has already changes nothing.
pub(crate) struct Typing {
    name: String,
    reader: FrameReader<OwnedReadHalf>,
    write: OwnedWriteHalf,
}

impl Typing {
    pub async fn start(env: &Env, name: &str) -> anyhow::Result<Self> {
        wait_for_service(env).await?;
        let session = list(env).await?.into_iter().find(|s| s.name == name);
        let size = session.with_context(|| format!("no session named {name} here"))?.size;
        let (mut reader, mut write) = node(env).await?;
        let attach = mp::Request::Attach { name: name.to_string(), size, history: 0, read_only: false };
        mp::write_msg(&mut write, tag::REQUEST, &attach).await?;
        match answer(&mut reader).await.with_context(|| format!("attach {name}"))? {
            mp::Response::Attached { .. } => Ok(Self { name: name.to_string(), reader, write }),
            other => bail!("attach {name}: {other:?}"),
        }
    }

    pub async fn keys(&mut self, text: &str) -> anyhow::Result<()> {
        let typed = tokio::time::timeout(TYPE_LIMIT, mp::write_frame(&mut self.write, tag::DATA, text.as_bytes()));
        typed.await.with_context(|| format!("{} takes no keys", self.name))?.with_context(|| format!("type into {}", self.name))
    }

    /// Lets `time` pass. The screen comes meanwhile; nothing here needs it.
    /// An error: the session ended.
    pub async fn wait(&mut self, time: Duration) -> anyhow::Result<()> {
        match tokio::time::timeout(time, self.drain()).await {
            Ok(()) => bail!("{} ended", self.name),
            Err(_) => Ok(()),
        }
    }

    /// Until the node closes the connection.
    async fn drain(&mut self) {
        while let Ok(Some(_)) = self.reader.next().await {}
    }

    /// Detaches. The node closes the connection when it has taken all that was
    /// typed; closed from here, it could lose that.
    pub async fn end(mut self) {
        if mp::write_frame(&mut self.write, tag::DETACH, &[]).await.is_ok() {
            let _ = tokio::time::timeout(TYPE_LIMIT, self.drain()).await;
        }
    }
}

/// Types `text` into the session `name` on this machine's node.
pub async fn type_into(env: &Env, name: &str, text: &str) -> anyhow::Result<()> {
    let mut typing = Typing::start(env, name).await?;
    typing.keys(text).await?;
    typing.end().await;
    Ok(())
}

/// Types `text` into the session `name` and sends it.
pub async fn submit(env: &Env, name: &str, text: &str) -> anyhow::Result<()> {
    let mut typing = Typing::start(env, name).await?;
    typing.keys(text).await?;
    typing.wait(BEFORE_ENTER).await?;
    typing.keys("\r").await?;
    typing.end().await;
    Ok(())
}

/// (name, leader pid) of each session on this machine's node (the Logbook
/// asks every 2 seconds). Never starts a node.
pub async fn sessions(env: &Env) -> anyhow::Result<Vec<(String, u32)>> {
    Ok(list(env).await?.into_iter().map(|s| (s.name, s.pid)).collect())
}

/// The node's answer to a request, skipping other frames.
pub(crate) async fn answer(reader: &mut FrameReader<OwnedReadHalf>) -> anyhow::Result<mp::Response> {
    let read = async {
        loop {
            let frame = reader.next().await?.context("the manymux node closed the connection")?;
            if frame.tag == tag::RESPONSE {
                return match mp::decode::<mp::Response>(&frame.body)? {
                    mp::Response::Error(e) => Err(anyhow::anyhow!("{e}")),
                    response => Ok(response),
                };
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read).await.context("the manymux node did not answer")?
}

/// Paths as one line for a prompt: each shell-quoted when it needs it, a
/// space after each. No control characters, which would be keys (Enter,
/// Escape): a delivery has none (`files::checked`), and a path that has one
/// anyway loses it here.
pub fn typed_paths(paths: &[String]) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._-+~@%:,=".contains(c);
    paths
        .iter()
        .map(|p| p.chars().filter(|c| !c.is_control()).collect::<String>())
        .map(|p| if !p.is_empty() && p.chars().all(safe) { format!("{p} ") } else { sh_word(&p) + " " })
        .collect()
}

/// manymux's machine list: `$MM_CONFIG_DIR/hosts.toml`, else
/// `<config dir>/manymux/hosts.toml`, as manymux finds it in `env` (etd's own
/// environment, a service's, can be another).
pub fn hosts_file(env: &Env) -> Option<std::path::PathBuf> {
    match env.get("MM_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => Some(std::path::PathBuf::from(dir).join("hosts.toml")),
        None => {
            let xdg = env.get("XDG_CONFIG_HOME").map(PathBuf::from).filter(|d| d.is_absolute() && !cfg!(target_os = "macos"));
            let dir = match xdg {
                Some(xdg) => xdg.join("manymux"),
                None => manymux::config::config_dir_for(&crate::ops::home(env).ok()?),
            };
            Some(dir.join("hosts.toml"))
        }
    }
}

/// The text of a `hosts.toml` listing `names`.
pub fn hosts_toml(names: &[String]) -> String {
    let mut text = String::from("hosts = [\n");
    for name in names {
        text.push_str(&format!("    \"{}\",\n", name.replace('\\', "\\\\").replace('"', "\\\"")));
    }
    text.push_str("]\n");
    text
}

/// Writes `names` as manymux's machine list, if it differs. The node watches
/// the file and starts following new machines (through `MM_SSH`). True if
/// it changed.
pub fn write_hosts(path: &std::path::Path, names: &[String]) -> anyhow::Result<bool> {
    let text = hosts_toml(names);
    if std::fs::read_to_string(path).is_ok_and(|old| old == text) {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    et_proto::private::write(path, text.as_bytes())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn typed_paths_quote_only_when_needed() {
        let paths = ["/h/etd-downloads/a.png".to_string(), "/h/etd-downloads/notes (2).md".to_string(), "/h/it's".to_string()];
        assert_eq!(typed_paths(&paths), "/h/etd-downloads/a.png '/h/etd-downloads/notes (2).md' '/h/it'\\''s' ");
        // Never a key: no Enter, Escape or Ctrl-C from a file's name.
        let paths = ["/h/foo'\rid\r".to_string(), "/h/a\nb".to_string(), "/h/\x1b[Ac\x03".to_string()];
        assert_eq!(typed_paths(&paths), "'/h/foo'\\''id' /h/ab '/h/[Ac' ");
    }

    /// A login PATH without ~/.local/bin (bash on macOS) still finds mm.
    #[test]
    fn mm_is_found_in_local_bin_off_the_path() {
        let home = tempfile::tempdir().unwrap();
        let env: Env = [("PATH".to_string(), "/nowhere-etd-test".to_string()), ("HOME".to_string(), home.path().display().to_string())]
            .into_iter()
            .collect();
        let local = home.path().join(".local/bin/mm");
        if !std::path::Path::new("/usr/local/bin/mm").is_file() && !std::path::Path::new("/opt/homebrew/bin/mm").is_file() {
            assert!(!available(&env));
        }
        std::fs::create_dir_all(local.parent().unwrap()).unwrap();
        std::fs::write(&local, "").unwrap();
        assert_ne!(mm_path(&env).as_ref(), Some(&local), "a file that is not executable is not mm");
        std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(available(&env));
        assert_eq!(mm_path(&env), Some(local));
    }

    #[test]
    fn no_machines_added_is_not_a_machine() {
        assert_eq!(host_names("no machines added; `mm add <ssh-host>`\n"), Vec::<String>::new());
        assert_eq!(host_names("gmktec\nmac-mini\n"), ["gmktec", "mac-mini"]);
        assert_eq!(host_names(""), Vec::<String>::new());
    }

    #[test]
    fn hosts_file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manymux/hosts.toml");
        let names = vec!["gmktec".to_string(), "mac-mini".to_string()];
        assert!(write_hosts(&path, &names).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hosts = [\n    \"gmktec\",\n    \"mac-mini\",\n]\n");
        assert!(!write_hosts(&path, &names).unwrap(), "unchanged");
        assert_eq!(hosts_toml(&[]), "hosts = [\n]\n");
        // As the node of the login environment finds it, not as etd's own does.
        let file = |vars: &[(&str, &str)]| hosts_file(&vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()).unwrap();
        assert_eq!(file(&[("MM_CONFIG_DIR", "/x")]), std::path::Path::new("/x/hosts.toml"));
        let (own, xdg) = match cfg!(target_os = "macos") {
            true => ("/h/Library/Application Support/manymux/hosts.toml", "/h/Library/Application Support/manymux/hosts.toml"),
            false => ("/h/.config/manymux/hosts.toml", "/c/manymux/hosts.toml"),
        };
        assert_eq!(file(&[("HOME", "/h")]), std::path::Path::new(own));
        assert_eq!(file(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/c")]), std::path::Path::new(xdg));
        assert_eq!(file(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "not/absolute")]), std::path::Path::new(own));
    }
}
