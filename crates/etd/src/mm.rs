//! manymux on this machine: `mm hosts`, `mm agent`, manymux's machine list,
//! and typing into a session (`type_into`). For the app, etd only starts
//! `mm agent` and moves the bytes. Other machines are reached through the
//! network (local.rs).
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context};
use manymux::proto::{self as mp, tag, FrameReader};
use tokio::process::{ChildStdin, Command};

use crate::group::{run_with_group_timeout, GRACE};
use crate::tmux::Env;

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
    places.into_iter().find(|p| p.is_file())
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
    tokio::net::UnixStream::connect(node_socket(env)).await.is_ok()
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

/// Types `text` into the session `name` on this machine's node, as a
/// keyboard would. A session's size is the smallest of its attached
/// clients' sizes, so attaching at the size it has already changes nothing:
/// list it for its size, attach at that size, type, detach.
pub async fn type_into(env: &Env, name: &str, text: &str) -> anyhow::Result<()> {
    wait_for_service(env).await?;
    let (_list, mut stdin, mut reader) = agent(env)?;
    mp::write_msg(&mut stdin, tag::REQUEST, &mp::Request::List).await?;
    let size = match answer(&mut reader).await? {
        mp::Response::Sessions(list) => {
            list.into_iter().find(|s| s.name == name).map(|s| s.size).with_context(|| format!("no session named {name} here"))?
        }
        other => bail!("mm list: {other:?}"),
    };
    let (mut child, mut stdin, mut reader) = agent(env)?;
    let attach = mp::Request::Attach { name: name.to_string(), size, history: 0, read_only: false };
    mp::write_msg(&mut stdin, tag::REQUEST, &attach).await?;
    match answer(&mut reader).await? {
        mp::Response::Attached { .. } => {}
        other => bail!("attach {name}: {other:?}"),
    }
    mp::write_frame(&mut stdin, tag::DATA, text.as_bytes()).await?;
    mp::write_frame(&mut stdin, tag::DETACH, &[]).await?;
    drop(stdin);
    // The screen comes back while attached; nothing here needs it.
    let drain = async { while let Ok(Some(_)) = reader.next().await {} };
    let _ = tokio::time::timeout(Duration::from_secs(5), drain).await;
    let _ = child.kill().await;
    Ok(())
}

/// Types `text` into the session `name` and sends it. Enter comes apart, so
/// the agent's input box takes the line as typed, not as a paste.
pub async fn submit(env: &Env, name: &str, text: &str) -> anyhow::Result<()> {
    type_into(env, name, text).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    type_into(env, name, "\r").await
}

/// (name, leader pid) of each session on this machine's node, asked on its
/// socket (the Logbook asks every 2 seconds). A node answers one request per
/// connection, and `mm agent` is only a pipe to that socket, so this opens
/// one connection per call and no process. Never starts a node.
pub async fn sessions(env: &Env) -> anyhow::Result<Vec<(String, u32)>> {
    let node = tokio::net::UnixStream::connect(node_socket(env)).await.context("no manymux node yet")?;
    let (read, mut write) = node.into_split();
    let mut reader = FrameReader::new(read);
    mp::write_msg(&mut write, tag::REQUEST, &mp::Request::List).await?;
    match answer(&mut reader).await? {
        mp::Response::Sessions(list) => Ok(list.into_iter().map(|s| (s.name, s.pid)).collect()),
        other => bail!("mm list: {other:?}"),
    }
}

/// A local `mm agent` with its pipes. The child dies when dropped.
fn agent(env: &Env) -> anyhow::Result<(tokio::process::Child, ChildStdin, FrameReader<tokio::process::ChildStdout>)> {
    let mut child = agent_local(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("start `mm agent`")?;
    let stdin = child.stdin.take().context("stdin")?;
    let reader = FrameReader::new(child.stdout.take().context("stdout")?);
    Ok((child, stdin, reader))
}

/// The node's answer to a request, skipping other frames.
async fn answer<R: tokio::io::AsyncRead + Unpin>(reader: &mut FrameReader<R>) -> anyhow::Result<mp::Response> {
    let read = async {
        loop {
            let frame = reader.next().await?.context("mm agent ended")?;
            if frame.tag == tag::RESPONSE {
                return match mp::decode::<mp::Response>(&frame.body)? {
                    mp::Response::Error(e) => Err(anyhow::anyhow!("{e}")),
                    response => Ok(response),
                };
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read).await.context("mm agent did not answer")?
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
        .map(|p| if !p.is_empty() && p.chars().all(safe) { format!("{p} ") } else { format!("'{}' ", p.replace('\'', "'\\''")) })
        .collect()
}

/// manymux's machine list: `$MM_CONFIG_DIR/hosts.toml`, else
/// `<config dir>/manymux/hosts.toml`, as manymux finds it.
pub fn hosts_file(env: &Env) -> Option<std::path::PathBuf> {
    match env.get("MM_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => Some(std::path::PathBuf::from(dir).join("hosts.toml")),
        None => Some(dirs::config_dir()?.join("manymux").join("hosts.toml")),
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
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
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
        let env: Env = [("MM_CONFIG_DIR".to_string(), "/x".to_string())].into_iter().collect();
        assert_eq!(hosts_file(&env).unwrap(), std::path::Path::new("/x/hosts.toml"));
    }
}
