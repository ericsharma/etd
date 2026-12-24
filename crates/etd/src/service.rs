//! `etd install` / `etd uninstall`, without Nix (Nix users enable the
//! flake's Home Manager module instead).
//!
//! `etd install` sets up two user services, systemd on Linux, launchd on
//! macOS (not tested on macOS yet):
//! - etd itself;
//! - the manymux node (`mm daemon --no-notify`) with `MM_SSH=etd-ssh`, after
//!   installing `mm` (manymux's installer, pinned) when it is missing.
//!
//! It also adds one marked line that sets `MM_SSH` to the user's shell
//! startup file (D5). It never restarts a running manymux node and
//! `etd uninstall` never stops one: a node restart ends every session.
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{bail, Context};

use crate::config::{self, Paths};

const ETD_UNIT: &str = "etd.service";
const MM_UNIT: &str = "manymux.service";
const ETD_LABEL: &str = "xyz.ericsharma.etd";
const MM_LABEL: &str = "xyz.ericsharma.etd.manymux";
/// E.T. for macOS runs etd as its login item, under one of these labels (the
/// second when macOS lost the app of the first).
const APP_LABELS: [&str; 2] = ["xyz.ericsharma.et.etd", "xyz.ericsharma.et.etd.path"];
/// In every file etd writes, so `uninstall` removes only its own.
const MARK: &str = "Installed by etd install";
/// The manymux release etd is built and tested with.
const MM_VERSION: &str = "0.2.2";

/// A user service: what runs, with which environment.
#[derive(Debug, Clone)]
pub struct Service {
    pub description: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Restart on any exit (etd), or only on a failure (the manymux node).
    pub always: bool,
    pub log: PathBuf,
    /// The manymux node: the path of `etd`, for `etd node-ready`. The service
    /// then owns the node's socket, see `systemd_unit` and `launchd_plist`.
    pub node: Option<String>,
}

/// `etd node-ready`: the socket belongs to another process.
pub const TAKEN: i32 = 75;

/// Waits until this machine's manymux node listens and is the process `pid`.
/// `ExecStartPost` of manymux.service runs it, so `systemctl --user restart
/// manymux && mm checkpoint restore` finds the service's node and does not
/// start another one. Returns the exit code: `TAKEN` only if another process
/// holds the socket; any other failure must not stop the node.
pub async fn node_ready(pid: i32, limit: Duration) -> i32 {
    let socket = crate::mm::node_socket(&std::env::vars().collect());
    let end = tokio::time::Instant::now() + limit;
    let mut other = None;
    while tokio::time::Instant::now() < end {
        if let Ok(stream) = tokio::net::UnixStream::connect(&socket).await {
            other = stream.peer_cred().ok().and_then(|c| c.pid());
            if other == Some(pid) {
                return 0;
            }
        }
        // SAFETY: signal 0 only asks if the process exists.
        if unsafe { libc::kill(pid, 0) } != 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    match other {
        Some(other) => {
            eprintln!("the manymux node on {} is process {other}, not this service's {pid}", socket.display());
            TAKEN
        }
        None => {
            eprintln!("no manymux node listens on {}", socket.display());
            1
        }
    }
}

fn quote_systemd(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The manymux node's unit also has (flake.nix writes the same lines):
/// - ExecStartPre `mm stop`: ends a node that an `mm` command started while
///   the service was down. Without `--force` it leaves a node with sessions
///   alone; the unit then tries again until that node is empty.
/// - ExecStartPost `etd node-ready`: a start is done when this node listens.
/// - no start limit: it never gives up on the socket.
pub fn systemd_unit(s: &Service) -> String {
    let exec: Vec<String> = s.args.iter().map(|a| quote_systemd(a)).collect();
    let (mut limit, mut pre, mut post) = ("", String::new(), String::new());
    if let Some(etd) = &s.node {
        limit = "StartLimitIntervalSec=0\n";
        pre = format!("ExecStartPre=-{} stop\n", exec[0]);
        post = format!("ExecStartPost=/bin/sh -c '\"$$0\" node-ready \"$$1\"; [ $$? != {TAKEN} ]' {} $MAINPID\n", quote_systemd(etd));
    }
    let mut text =
        format!("# {MARK}\n[Unit]\nDescription={}\n{limit}\n[Service]\n{pre}ExecStart={}\n{post}", s.description, exec.join(" "));
    for (k, v) in &s.env {
        text.push_str(&format!("Environment={}\n", quote_systemd(&format!("{k}={v}"))));
    }
    text.push_str(&format!(
        "Restart={}\nRestartSec=2\n\n[Install]\nWantedBy=default.target\n",
        if s.always { "always" } else { "on-failure" }
    ));
    text
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// `mm stop`, then the node in the same process: launchd has no ExecStartPre.
const TAKE_OVER: &str = r#""$0" stop; exec "$0" "$@""#;

/// The manymux node first ends an empty node that is in its way, as in
/// `systemd_unit`; launchd starts it again until it owns the socket.
pub fn launchd_plist(label: &str, s: &Service) -> String {
    let wrap: &[&str] = if s.node.is_some() { &["/bin/sh", "-c", TAKE_OVER] } else { &[] };
    let args: String =
        wrap.iter().copied().chain(s.args.iter().map(String::as_str)).map(|a| format!("<string>{}</string>", xml_escape(a))).collect();
    let env: String = s.env.iter().map(|(k, v)| format!("<key>{}</key><string>{}</string>", xml_escape(k), xml_escape(v))).collect();
    let log = xml_escape(&s.log.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- {MARK} -->
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key><array>{args}</array>
  <key>EnvironmentVariables</key><dict>{env}</dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#
    )
}

const BEGIN: &str = "# >>> etd: manymux reaches the network's machines through etd >>>";
const END: &str = "# <<< etd <<<";

/// `text` without etd's block, and with `block` added at the end if given.
pub fn with_block(text: &str, block: Option<&str>) -> String {
    let mut out = String::new();
    let mut inside = false;
    for line in text.lines() {
        if line == BEGIN {
            inside = true;
        } else if line == END && inside {
            inside = false;
        } else if !inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    if let Some(block) = block {
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(&format!("{BEGIN}\n{block}\n{END}\n"));
    }
    out
}

fn home() -> anyhow::Result<PathBuf> {
    dirs::home_dir().context("no home directory")
}

/// The startup file and the line that sets `MM_SSH` in the user's shell.
fn shell_file(shell: &str, etd_ssh: &Path) -> anyhow::Result<Option<(PathBuf, String)>> {
    let home = home()?;
    let value = etd_ssh.display().to_string().replace('\'', "'\\''");
    Ok(match shell.rsplit('/').next().unwrap_or("") {
        // ~/.zshenv: read by every zsh, interactive or not.
        "zsh" => Some((home.join(".zshenv"), format!("export MM_SSH='{value}'"))),
        "bash" => Some((home.join(".bashrc"), format!("export MM_SSH='{value}'"))),
        "fish" => Some((home.join(".config/fish/conf.d/etd.fish"), format!("set -gx MM_SSH '{value}'"))),
        _ => None,
    })
}

fn login_shell() -> String {
    std::env::var("SHELL").unwrap_or_default()
}

fn unit_dir() -> anyhow::Result<PathBuf> {
    Ok(dirs::config_dir().context("no config directory")?.join("systemd/user"))
}

fn plist_path(label: &str) -> anyhow::Result<PathBuf> {
    Ok(home()?.join("Library/LaunchAgents").join(format!("{label}.plist")))
}

fn run(cmd: &str, args: &[&str]) -> anyhow::Result<()> {
    let status = Command::new(cmd).args(args).status().with_context(|| format!("run {cmd}"))?;
    if !status.success() {
        bail!("{cmd} {}: {status}", args.join(" "));
    }
    Ok(())
}

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// `mm` on PATH, or where manymux's installer puts it.
fn find_mm() -> Option<PathBuf> {
    let mut places: Vec<PathBuf> =
        std::env::var_os("PATH").map(|p| std::env::split_paths(&p).map(|d| d.join("mm")).collect()).unwrap_or_default();
    if let Ok(home) = home() {
        places.push(home.join(".local/bin/mm"));
    }
    places.push("/usr/local/bin/mm".into());
    places.into_iter().find(|p| p.is_file())
}

fn mm_version(mm: &Path) -> Option<String> {
    let out = Command::new(mm).arg("--version").output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `mm`, installed with manymux's own installer (it checks the checksum and
/// signature) when it is missing.
fn ensure_mm() -> anyhow::Result<PathBuf> {
    if let Some(mm) = find_mm() {
        let version = mm_version(&mm).unwrap_or_default();
        if !version.starts_with(&format!("mm {MM_VERSION}")) {
            eprintln!("note: {} is {version:?}; etd is tested with manymux {MM_VERSION}", mm.display());
        }
        return Ok(mm);
    }
    println!("installing manymux {MM_VERSION} (mm)…");
    let script =
        format!("curl -fsSL https://raw.githubusercontent.com/rayfish/manymux/v{MM_VERSION}/install.sh | MM_VERSION=v{MM_VERSION} sh");
    run("/bin/sh", &["-c", &script])?;
    find_mm().context("manymux's installer finished, but mm is not in PATH, ~/.local/bin or /usr/local/bin")
}

/// A manymux node answers on the default socket.
fn node_running() -> bool {
    UnixStream::connect(crate::mm::node_socket(&Default::default())).is_ok()
}

/// manymux's machine list, if it already lists machines. etd manages the list
/// only when it is empty or missing, so a user's own `mm add` list stays.
fn own_mm_hosts() -> Option<String> {
    let path =
        std::env::var_os("MM_CONFIG_DIR").map(PathBuf::from).or_else(|| dirs::config_dir().map(|d| d.join("manymux")))?.join("hosts.toml");
    let text = std::fs::read_to_string(path).ok()?;
    text.contains('"').then_some(text)
}

fn written_by_etd(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| t.contains(MARK))
}

/// The environment of etd's service as `etd install` wrote it (none if
/// something else wrote the file).
fn installed_env() -> Vec<(String, String)> {
    let path = if cfg!(target_os = "macos") { plist_path(ETD_LABEL) } else { unit_dir().map(|d| d.join(ETD_UNIT)) };
    let text = path.ok().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    if text.contains(MARK) {
        service_env(&text)
    } else {
        Vec::new()
    }
}

/// The environment in a plist from `launchd_plist` or a unit from `systemd_unit`.
pub fn service_env(text: &str) -> Vec<(String, String)> {
    let xml_unescape = |t: &str| t.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
    let mut env = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(quoted) = line.strip_prefix("Environment=") {
            let raw = quoted.strip_prefix('"').and_then(|q| q.strip_suffix('"')).unwrap_or(quoted);
            let mut pair = String::new();
            let mut chars = raw.chars();
            while let Some(c) = chars.next() {
                pair.push(if c == '\\' { chars.next().unwrap_or('\\') } else { c });
            }
            if let Some((k, v)) = pair.split_once('=') {
                env.push((k.to_string(), v.to_string()));
            }
        } else if let Some(rest) = line.strip_prefix("<key>EnvironmentVariables</key><dict>") {
            let dict = rest.split("</dict>").next().unwrap_or_default();
            for item in dict.split("<key>").skip(1) {
                let Some((k, rest)) = item.split_once("</key><string>") else { continue };
                let Some((v, _)) = rest.split_once("</string>") else { continue };
                env.push((xml_unescape(k), xml_unescape(v)));
            }
        }
    }
    env
}

/// Who runs the etd at `exe`: `nix` (a Nix module), `app` (E.T. for macOS,
/// from its bundle), `cli` (`etd install`), or `manual`.
pub fn manager(exe: &Path) -> &'static str {
    if exe.starts_with("/nix/store") {
        "nix"
    } else if exe.to_string_lossy().contains(".app/Contents/") {
        "app"
    } else if [plist_path(ETD_LABEL), unit_dir().map(|d| d.join(ETD_UNIT))]
        .into_iter()
        .flatten()
        .any(|p| written_by_etd(&p) && std::fs::read_to_string(&p).is_ok_and(|t| t.contains(&*exe.to_string_lossy())))
    {
        "cli"
    } else {
        "manual"
    }
}

/// `with_service: false` (`etd install --no-service`): everything but etd's
/// own service, for E.T. for macOS, which runs etd as its own login item.
/// On a Mac where that login item is loaded, `etd install` does the same: a
/// second etd cannot start next to it and would be restarted for ever.
pub fn install(paths: &Paths, with_service: bool) -> anyhow::Result<()> {
    let app = if cfg!(target_os = "macos") && with_service { app_service(launchd_works) } else { None };
    let with_service = with_service && app.is_none();
    let exe = std::env::current_exe()?.canonicalize()?;
    if exe.starts_with("/nix/store") {
        eprintln!("note: {} is in the Nix store; a garbage collection can remove it.", exe.display());
        eprintln!("      With Nix, prefer the flake's module (services.etd.enable = true).");
    }
    let etd_ssh = exe.with_file_name("etd-ssh");
    if !etd_ssh.is_file() {
        bail!("{} is missing: it is installed with etd", etd_ssh.display());
    }
    let mm = ensure_mm()?;
    let home = home()?;
    let logs = if cfg!(target_os = "macos") { home.join("Library/Logs") } else { paths.state.clone() };

    let mut etd_env = Vec::new();
    match own_mm_hosts() {
        None => etd_env.push(("ETD_MANYMUX_HOSTS".to_string(), "1".to_string())),
        Some(_) if with_service => {
            println!("note: manymux already lists machines (~/.config/manymux/hosts.toml), so etd leaves that list alone.");
            println!("      Empty it and run `etd install` again to let etd keep it equal to the network.");
        }
        Some(_) => {}
    }
    // A setting the shell does not have comes from the service installed now:
    // an update (install.sh) runs `etd install` in a shell with none of them,
    // and so dropped the proxy. Set to empty, the shell drops it.
    let installed = installed_env();
    let mut kept = Vec::new();
    let mut from_installed = |name: &str| {
        let value = installed.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
        if std::env::var_os(name).is_none() && value.is_some() {
            kept.push(name.to_string());
            return value;
        }
        None
    };
    // Own relays: `ETD_RELAYS=… etd install` keeps the setting in the service.
    let relays = config::relays_from_env()?;
    if !relays.is_empty() {
        let list: Vec<&str> = relays.iter().map(|u| u.as_str()).collect();
        etd_env.push(("ETD_RELAYS".to_string(), list.join(",")));
    } else if let Some(value) = from_installed("ETD_RELAYS") {
        etd_env.push(("ETD_RELAYS".to_string(), value));
    }
    // LAN forwarding, `etd proxy`, the Board's machine, a fixed port: `etd install` keeps these too.
    for name in ["ETD_FORWARD", "ETD_LAN_BOOKMARKS", "ETD_PROXY", "ETD_PROXY_VIA", "ETD_PROXY_ROUTE", "ETD_BOARD", "ETD_PORT"] {
        if let Some(value) = std::env::var(name).ok().filter(|v| !v.trim().is_empty()).or_else(|| from_installed(name)) {
            etd_env.push((name.to_string(), value));
        }
    }
    if !kept.is_empty() {
        println!("kept from the installed service: {} (set one to empty to drop it)", kept.join(", "));
    }
    let etd = Service {
        description: "etd: reach this machine from E.T. over iroh".into(),
        args: vec![exe.display().to_string()],
        env: etd_env,
        always: true,
        log: logs.join("etd.log"),
        node: None,
    };
    let node = Service {
        description: "manymux node: persistent terminal sessions (MM_SSH=etd-ssh)".into(),
        args: vec![mm.display().to_string(), "daemon".into(), "--no-notify".into()],
        env: vec![("MM_SSH".into(), etd_ssh.display().to_string())],
        always: false,
        log: logs.join("manymux-daemon.log"),
        node: Some(exe.display().to_string()),
    };
    let ours = if cfg!(target_os = "macos") { plist_path(MM_LABEL)? } else { unit_dir()?.join(MM_UNIT) };
    let start_node = if node_running() && !written_by_etd(&ours) {
        println!("note: a manymux node already runs, not started by etd. It stays as it is.");
        println!("      For it to reach the network's machines, give it MM_SSH={}", etd_ssh.display());
        false
    } else {
        true
    };

    if cfg!(target_os = "macos") {
        if with_service {
            install_launchd(ETD_LABEL, &etd, true)?;
        }
        if start_node {
            install_launchd(MM_LABEL, &node, false)?;
        }
    } else {
        if with_service {
            install_systemd(ETD_UNIT, &etd, true)?;
        }
        if start_node {
            install_systemd(MM_UNIT, &node, false)?;
        }
        let linger = Command::new("loginctl").args(["show-user", &uid().to_string(), "-p", "Linger"]).output();
        if linger.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "Linger=no") {
            println!("note: etd and manymux stop when you log out. To keep them running, run:");
            println!("      loginctl enable-linger $USER");
        }
    }

    match shell_file(&login_shell(), &etd_ssh)? {
        Some((file, line)) => {
            let old = std::fs::read_to_string(&file).unwrap_or_default();
            let new = with_block(&old, Some(&line));
            if new != old {
                if let Some(dir) = file.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                std::fs::write(&file, new)?;
                println!("added MM_SSH to {} (open a new terminal for it)", file.display());
            }
        }
        None => println!("note: set MM_SSH={} in your shell's startup file", etd_ssh.display()),
    }

    if let Some(label) = app {
        remove_second_service()?;
        println!("E.T. for Mac already runs etd here ({label}), so no second etd service is installed.");
        let unused = unused_settings(&etd.env);
        if !unused.is_empty() {
            println!("note: E.T.'s etd does not use these settings: {}", unused.join(", "));
        }
    } else if !with_service {
        println!("manymux is set up; etd's own service is not (--no-service).");
        return Ok(());
    }
    for _ in 0..40 {
        if config::running_status(paths)?.is_some() {
            println!("etd is running. `etd invite` adds a phone; `etd invite --machine` adds a machine.");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if app.is_some() {
        bail!("E.T.'s etd does not answer. Restart this Mac, then open E.T.; see {}", etd.log.display());
    }
    bail!("etd did not start in 20 s; see {}", etd.log.display())
}

/// The label under which E.T. for macOS runs etd, if it does.
fn app_service(works: impl Fn(&str) -> bool) -> Option<&'static str> {
    APP_LABELS.into_iter().find(|label| works(label))
}

/// The settings of an `etd install` service that E.T.'s etd does not have
/// (its plist is fixed, and sets ETD_MANYMUX_HOSTS itself).
fn unused_settings(env: &[(String, String)]) -> Vec<&str> {
    env.iter().map(|(name, _)| name.as_str()).filter(|name| *name != "ETD_MANYMUX_HOSTS").collect()
}

/// Stops and removes the etd service that an older `etd install` put next to
/// E.T.'s. A plist that etd did not write stays.
fn remove_second_service() -> anyhow::Result<()> {
    let path = plist_path(ETD_LABEL)?;
    if !written_by_etd(&path) {
        return Ok(());
    }
    if launchd_loaded(ETD_LABEL) {
        run("launchctl", &["bootout", &format!("gui/{}/{ETD_LABEL}", uid())])?;
    }
    std::fs::remove_file(&path)?;
    println!("removed the second etd service: {}", path.display());
    Ok(())
}

fn launchd_loaded(label: &str) -> bool {
    launchd_print(label).is_some()
}

/// Loaded, and launchd can start its program. E.T.'s login item stays loaded
/// when macOS lost the app behind it (Board #104): no etd of E.T.'s runs then,
/// and removing the one of `etd install` would leave the Mac without any.
fn launchd_works(label: &str) -> bool {
    launchd_print(label).is_some_and(|job| can_start(&job))
}

/// `launchctl print` of a label, if it is loaded.
fn launchd_print(label: &str) -> Option<String> {
    let out = Command::new("launchctl").args(["print", &format!("gui/{}/{label}", uid())]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn can_start(job: &str) -> bool {
    !job.lines().any(|line| line.trim() == "job state = spawn failed")
}

/// Writes the unit. etd restarts; the manymux node only starts if it is
/// not running (a restart would end its sessions).
fn install_systemd(name: &str, service: &Service, restart: bool) -> anyhow::Result<()> {
    let path = unit_dir()?.join(name);
    std::fs::create_dir_all(path.parent().unwrap())?;
    let text = systemd_unit(service);
    let changed = std::fs::read_to_string(&path).map_or(true, |old| old != text);
    std::fs::write(&path, &text)?;
    run("systemctl", &["--user", "daemon-reload"])?;
    run("systemctl", &["--user", "enable", name])?;
    if restart {
        run("systemctl", &["--user", "restart", name])?;
    } else {
        run("systemctl", &["--user", "start", name])?;
        if changed {
            println!("note: {name} changed; a running node uses it from its next start (a restart ends its sessions)");
        }
    }
    println!("installed {}", path.display());
    Ok(())
}

/// Loads the launchd agent `label` from `plist`, in place of a loaded one.
pub(crate) fn launchd_reload(label: &str, plist: &Path) -> anyhow::Result<()> {
    let domain = format!("gui/{}", uid());
    if launchd_loaded(label) {
        let _ = Command::new("launchctl").args(["bootout", &format!("{domain}/{label}")]).status();
        // bootout returns before launchd lets the label go, and a bootstrap
        // until then fails with "5: Input/output error" (etd stayed stopped).
        for _ in 0..40 {
            if !launchd_loaded(label) {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    let mut tries = 0;
    loop {
        tries += 1;
        match run("launchctl", &["bootstrap", &domain, &plist.display().to_string()]) {
            Err(_) if tries < 5 => std::thread::sleep(Duration::from_secs(1)),
            done => return done,
        }
    }
}

fn install_launchd(label: &str, service: &Service, restart: bool) -> anyhow::Result<()> {
    let path = plist_path(label)?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, launchd_plist(label, service))?;
    let domain = format!("gui/{}", uid());
    let target = format!("{domain}/{label}");
    let plist = path.display().to_string();
    let loaded = || launchd_loaded(label);
    if loaded() && !restart {
        println!("note: {label} is loaded; it uses the new settings from its next start (a restart ends its sessions)");
        println!("installed {}", path.display());
        return Ok(());
    }
    if let Err(e) = launchd_reload(label, &path) {
        // Still loaded: start that one again (the same plist path and binary).
        if !(loaded() && run("launchctl", &["kickstart", "-k", &target]).is_ok()) {
            return Err(e.context(format!("launchd did not start {label}. Run: launchctl bootstrap {domain} {plist}")));
        }
    }
    println!("installed {}", path.display());
    Ok(())
}

pub fn uninstall() -> anyhow::Result<()> {
    if cfg!(target_os = "macos") {
        let _ = Command::new("launchctl").args(["bootout", &format!("gui/{}/{ETD_LABEL}", uid())]).status();
        for label in [ETD_LABEL, MM_LABEL] {
            let path = plist_path(label)?;
            if written_by_etd(&path) {
                std::fs::remove_file(&path)?;
                println!("removed {}", path.display());
            }
        }
    } else {
        let _ = Command::new("systemctl").args(["--user", "disable", "--now", ETD_UNIT]).status();
        let _ = Command::new("systemctl").args(["--user", "disable", MM_UNIT]).status();
        for name in [ETD_UNIT, MM_UNIT] {
            let path = unit_dir()?.join(name);
            if written_by_etd(&path) {
                std::fs::remove_file(&path)?;
                println!("removed {}", path.display());
            }
        }
        run("systemctl", &["--user", "daemon-reload"])?;
    }
    if let Some((file, _)) = shell_file(&login_shell(), Path::new("etd-ssh"))? {
        if let Ok(old) = std::fs::read_to_string(&file) {
            let new = with_block(&old, None);
            if new != old {
                std::fs::write(&file, new)?;
                println!("removed MM_SSH from {}", file.display());
            }
        }
    }
    println!("The manymux node keeps running (stopping it would end its sessions); it stops at the next reboot.");
    println!("Your key and the network are kept. Delete the etd config directory to remove them.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> Service {
        Service {
            description: "manymux node".into(),
            args: vec!["/home/a b/.local/bin/mm".into(), "daemon".into(), "--no-notify".into()],
            env: vec![("MM_SSH".into(), "/home/a b/.local/bin/etd-ssh".into())],
            always: false,
            log: "/tmp/x.log".into(),
            node: None,
        }
    }

    #[test]
    fn no_second_etd_next_to_the_apps() {
        assert_eq!(app_service(|_| false), None);
        // An `etd install` service or its node is not the app's.
        assert_eq!(app_service(|l| l == ETD_LABEL || l == MM_LABEL), None);
        for label in APP_LABELS {
            assert_eq!(app_service(|l| l == label || l == ETD_LABEL), Some(label));
        }
    }

    #[test]
    fn an_app_login_item_that_cannot_start_is_not_an_etd() {
        // `launchctl print` on a Mac whose E.T. login item lost its app.
        let broken = "gui/501/xyz.ericsharma.et.etd = {\n\tstate = spawn scheduled\n\truns = 13068\n\tlast exit code = 78: EX_CONFIG\n\tjob state = spawn failed\n}\n";
        assert!(!can_start(broken));
        assert!(can_start("gui/501/xyz.ericsharma.et.etd = {\n\tstate = running\n\tpid = 812\n\tjob state = running\n}\n"));
        // It waits for its turn next to the etd of `etd install`: it can start.
        assert!(can_start("gui/501/xyz.ericsharma.et.etd = {\n\tstate = spawn scheduled\n\tlast exit code = 1\n\tjob state = exited\n}\n"));
    }

    #[test]
    fn names_the_settings_the_apps_etd_does_not_use() {
        let env = [("ETD_MANYMUX_HOSTS", "1"), ("ETD_PROXY", "127.0.0.1:8080")].map(|(k, v)| (k.to_string(), v.to_string()));
        assert_eq!(unused_settings(&env), ["ETD_PROXY"]);
        assert!(unused_settings(&env[..1]).is_empty());
    }

    #[test]
    fn unit_quotes_paths_and_environment() {
        let unit = systemd_unit(&service());
        assert!(unit.starts_with(&format!("# {MARK}\n")));
        assert!(unit.contains("ExecStart=\"/home/a b/.local/bin/mm\" \"daemon\" \"--no-notify\"\n"));
        assert!(unit.contains("Environment=\"MM_SSH=/home/a b/.local/bin/etd-ssh\"\n"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn plist_escapes_xml_and_carries_the_environment() {
        let mut s = service();
        s.args[0] = "/Users/a&b/mm".into();
        let plist = launchd_plist(MM_LABEL, &s);
        assert!(plist.contains("<string>/Users/a&amp;b/mm</string><string>daemon</string>"));
        assert!(plist.contains("<key>MM_SSH</key><string>/home/a b/.local/bin/etd-ssh</string>"));
        assert!(plist.contains(MARK));
        assert!(!plist.contains("a&b"));
    }

    /// The node's service takes its socket back (Board #113); etd's has none of it.
    #[test]
    fn the_nodes_service_owns_its_socket() {
        let mut s = service();
        assert!(!systemd_unit(&s).contains("ExecStartP") && !systemd_unit(&s).contains("StartLimit"));
        assert!(!launchd_plist(MM_LABEL, &s).contains("/bin/sh"));
        s.node = Some("/home/a b/.local/bin/etd".into());
        let unit = systemd_unit(&s);
        assert!(unit.contains("ExecStartPre=-\"/home/a b/.local/bin/mm\" stop\nExecStart="));
        assert!(unit.contains(" node-ready ") && unit.contains(" \"/home/a b/.local/bin/etd\" $MAINPID\n"));
        assert!(unit.contains("StartLimitIntervalSec=0\n\n[Service]"));
        assert_eq!(service_env(&unit), s.env);
        let plist = launchd_plist(MM_LABEL, &s);
        assert!(plist.contains("<string>/bin/sh</string><string>-c</string>"));
        assert!(
            plist.contains("</string><string>/home/a b/.local/bin/mm</string><string>daemon</string><string>--no-notify</string></array>")
        );
        assert_eq!(service_env(&plist), s.env);
    }

    /// An update reads the settings back from what it wrote before.
    #[test]
    fn the_environment_reads_back_from_the_plist_and_the_unit() {
        let mut s = service();
        s.env = vec![
            ("ETD_PROXY".into(), "127.0.0.1:8080".into()),
            ("ETD_PROXY_VIA".into(), "trigkey".into()),
            ("ETD_LAN_BOOKMARKS".into(), r#"A&B=http://a.local/?x=<1>,Q="q"\z"#.into()),
        ];
        assert_eq!(service_env(&launchd_plist(ETD_LABEL, &s)), s.env);
        assert_eq!(service_env(&systemd_unit(&s)), s.env);
        s.env.clear();
        assert!(service_env(&launchd_plist(ETD_LABEL, &s)).is_empty());
        assert!(service_env(&systemd_unit(&s)).is_empty());
    }

    #[test]
    fn manager_from_the_program_path() {
        assert_eq!(manager(Path::new("/nix/store/abc-etd/bin/etd")), "nix");
        assert_eq!(manager(Path::new("/Applications/E.T.app/Contents/MacOS/etd")), "app");
        assert_eq!(manager(Path::new("/opt/nowhere-etd-test/etd")), "manual");
    }

    #[test]
    fn shell_block_is_added_once_and_removed_cleanly() {
        let original = "export PATH=$PATH:~/bin\n";
        let added = with_block(original, Some("export MM_SSH='/x/etd-ssh'"));
        assert!(added.starts_with(original));
        assert_eq!(added.matches(BEGIN).count(), 1);
        let again = with_block(&added, Some("export MM_SSH='/y/etd-ssh'"));
        assert_eq!(again.matches(BEGIN).count(), 1, "replaced, not added twice");
        assert!(again.contains("/y/etd-ssh") && !again.contains("/x/etd-ssh"));
        assert_eq!(with_block(&again, None).trim_end(), original.trim_end());
    }
}
