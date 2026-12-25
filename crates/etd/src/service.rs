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
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context};
use sha2::{Digest, Sha256};

use crate::config::{self, Paths};
use crate::ops::sh_word;
use crate::tmux::Env;

const ETD_UNIT: &str = "etd.service";
const MM_UNIT: &str = "manymux.service";
const ETD_LABEL: &str = "xyz.ericsharma.etd";
const MM_LABEL: &str = "xyz.ericsharma.etd.manymux";
/// E.T. for macOS runs etd as its login item, under one of these labels (the
/// second when macOS lost the app of the first).
const APP_LABELS: [&str; 2] = ["xyz.ericsharma.et.etd", "xyz.ericsharma.et.etd.path"];
/// In every file etd writes, so `uninstall` removes only its own.
const MARK: &str = "Installed by etd install";
/// The manymux release etd is built and tested with, its commit, and the
/// SHA-256 of its installer (scripts/check-pins.sh compares the first two).
const MM_VERSION: &str = "0.2.2";
const MM_COMMIT: &str = "ee00f0786ea67ad65e780a9b47e554461f009c50";
const MM_INSTALLER: &str = "76e47064d0c56b597bcdc5b8f0b97925607d532889e0a8c480e527e1fbabe7c3";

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
    if pid <= 0 {
        // For kill(2) that is not a process, but a group of them, or all.
        eprintln!("not a process: {pid}");
        return 1;
    }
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

/// `text` as one word of a systemd unit, where `%` starts a specifier. A line
/// end would start another setting, so a text with one is refused.
pub(crate) fn unit_word(text: &str) -> anyhow::Result<String> {
    if text.contains(['\n', '\r', '\0']) {
        bail!("a systemd unit cannot hold a text with a line end: {text:?}");
    }
    Ok(format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%")))
}

/// `text` as an argument in a unit's command, where systemd also replaces
/// `$NAME`. Not for the program itself: there a `$` is only a `$`.
pub(crate) fn unit_arg(text: &str) -> anyhow::Result<String> {
    Ok(unit_word(text)?.replace('$', "$$"))
}

/// The words of a unit's setting, as `unit_word` wrote them.
fn unit_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' | '\'' if quote.is_none_or(|q| q == c) => {
                quote = if quote.is_none() { Some(c) } else { None };
                word.get_or_insert_default();
            }
            c if c.is_whitespace() && quote.is_none() => words.extend(word.take()),
            '\\' => word.get_or_insert_default().push(chars.next().unwrap_or('\\')),
            c => {
                if c == '%' {
                    chars.next_if_eq(&'%');
                }
                word.get_or_insert_default().push(c);
            }
        }
    }
    words.extend(word);
    words
}

/// The manymux node's unit also has (flake.nix writes the same lines):
/// - ExecStartPre `mm stop`: ends a node that an `mm` command started while
///   the service was down. Without `--force` it leaves a node with sessions
///   alone; the unit then tries again until that node is empty.
/// - ExecStartPost `etd node-ready`: a start is done when this node listens.
/// - no start limit: it never gives up on the socket.
pub fn systemd_unit(s: &Service) -> anyhow::Result<String> {
    let (program, args) = s.args.split_first().context("no program")?;
    let mut exec = vec![unit_word(program)?];
    for arg in args {
        exec.push(unit_arg(arg)?);
    }
    let (mut limit, mut pre, mut post) = ("", String::new(), String::new());
    if let Some(etd) = &s.node {
        limit = "StartLimitIntervalSec=0\n";
        pre = format!("ExecStartPre=-{} stop\n", exec[0]);
        post = format!("ExecStartPost=/bin/sh -c '\"$$0\" node-ready \"$$1\"; [ $$? != {TAKEN} ]' {} $MAINPID\n", unit_arg(etd)?);
    }
    let mut text =
        format!("# {MARK}\n[Unit]\nDescription={}\n{limit}\n[Service]\n{pre}ExecStart={}\n{post}", s.description, exec.join(" "));
    for (k, v) in &s.env {
        text.push_str(&format!("Environment={}\n", unit_word(&format!("{k}={v}")).with_context(|| k.clone())?));
    }
    text.push_str(&format!(
        "Restart={}\nRestartSec=2\n\n[Install]\nWantedBy=default.target\n",
        if s.always { "always" } else { "on-failure" }
    ));
    Ok(text)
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
/// Only a whole block is taken out: where the end marker is gone, nothing
/// says which of the lines after `BEGIN` are the user's, so all stay.
pub fn with_block(text: &str, block: Option<&str>) -> String {
    let mut out = String::new();
    // From the last `BEGIN` on, until its `END` comes.
    let mut open = String::new();
    for line in text.split_inclusive('\n') {
        match line.trim_end_matches(['\n', '\r']) {
            BEGIN => {
                out.push_str(&std::mem::take(&mut open));
                open.push_str(line);
            }
            END if !open.is_empty() => open.clear(),
            _ if !open.is_empty() => open.push_str(line),
            _ => out.push_str(line),
        }
    }
    out.push_str(&open);
    if let Some(block) = block {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(&format!("{BEGIN}\n{block}\n{END}\n"));
    }
    out
}

/// Puts `block` into the startup file, or with None takes etd's out. True if
/// the file changed. A file that cannot be read (not UTF-8) is left alone.
fn set_block(file: &Path, block: Option<&str>) -> anyhow::Result<bool> {
    let old = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", file.display())),
    };
    let new = with_block(&old, block);
    if block.is_none() && new.contains(BEGIN) {
        println!("note: the end of etd's lines in {} is gone. Remove these by hand: \"{BEGIN}\" and MM_SSH below it", file.display());
    }
    if new == old {
        return Ok(false);
    }
    if new.is_empty() && file.ends_with(FISH) {
        // etd's own file.
        std::fs::remove_file(file)?;
        return Ok(true);
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, new).with_context(|| format!("write {}", file.display()))?;
    Ok(true)
}

fn home() -> anyhow::Result<PathBuf> {
    dirs::home_dir().context("no home directory")
}

/// The files that `bash` reads as a login shell: only the first one there is.
const BASH_LOGIN: [&str; 3] = [".bash_profile", ".bash_login", ".profile"];
const FISH: &str = ".config/fish/conf.d/etd.fish";

/// The startup files in `home`, and the line there that sets `MM_SSH` in the
/// user's shell. None: a shell that etd does not know.
fn shell_files(shell: &str, home: &Path, etd_ssh: &Path) -> Option<(Vec<PathBuf>, String)> {
    let value = etd_ssh.display().to_string();
    let export = format!("export MM_SSH={}", sh_word(&value));
    match shell.rsplit('/').next().unwrap_or("") {
        // ~/.zshenv: read by every zsh, interactive or not.
        "zsh" => Some((vec![home.join(".zshenv")], export)),
        // A login bash (over SSH, and each terminal on macOS) reads no
        // ~/.bashrc, any other one reads only that.
        "bash" => {
            let login = BASH_LOGIN.iter().find(|name| home.join(name).exists()).unwrap_or(&".profile");
            Some((vec![home.join(".bashrc"), home.join(login)], export))
        }
        // In fish's quotes `\` escapes `'` and itself.
        "fish" => {
            let value = value.replace('\\', "\\\\").replace('\'', "\\'");
            Some((vec![home.join(FISH)], format!("set -gx MM_SSH '{value}'")))
        }
        _ => None,
    }
}

/// Every file that `shell_files` can name: the login shell may be another one
/// now than at the install.
fn all_shell_files(home: &Path) -> Vec<PathBuf> {
    [".zshenv", ".bashrc"].iter().chain(&BASH_LOGIN).chain(&[FISH]).map(|name| home.join(name)).collect()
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

/// This process's environment.
fn own_env() -> Env {
    std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect()
}

/// `mm`, where the running etd looks for it too.
fn find_mm() -> Option<PathBuf> {
    crate::mm::mm_path(&own_env())
}

fn mm_version(mm: &Path) -> Option<String> {
    let out = Command::new(mm).arg("--version").output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// manymux's installer as text, if it is the one etd knows.
fn checked_installer(bytes: Vec<u8>) -> anyhow::Result<String> {
    let sum = data_encoding::HEXLOWER.encode(&Sha256::digest(&bytes));
    if sum != MM_INSTALLER {
        bail!("manymux's installer has the SHA-256 {sum}, not {MM_INSTALLER}: not run");
    }
    Ok(String::from_utf8(bytes)?)
}

/// `mm`, installed with manymux's own installer (it checks the checksum and
/// signature of `mm`) when it is missing.
fn ensure_mm() -> anyhow::Result<PathBuf> {
    if let Some(mm) = find_mm() {
        let version = mm_version(&mm).unwrap_or_default();
        if !version.starts_with(&format!("mm {MM_VERSION}")) {
            eprintln!("note: {} is {version:?}; etd is tested with manymux {MM_VERSION}", mm.display());
        }
        return Ok(mm);
    }
    println!("installing manymux {MM_VERSION} (mm)…");
    let url = format!("https://raw.githubusercontent.com/rayfish/manymux/{MM_COMMIT}/install.sh");
    let limits = ["--proto", "=https", "--tlsv1.2", "--connect-timeout", "15", "--max-time", "60"];
    let got = Command::new("curl").arg("-fsSL").args(limits).arg(&url).stderr(Stdio::inherit()).output().context("run curl")?;
    if !got.status.success() {
        bail!("curl {url}: {}", got.status);
    }
    let script = checked_installer(got.stdout)?;
    let status = Command::new("/bin/sh").args(["-c", &script]).env("MM_VERSION", format!("v{MM_VERSION}")).status().context("run sh")?;
    if !status.success() {
        bail!("manymux's installer: {status}");
    }
    find_mm().context("manymux's installer finished, but mm is not in PATH, ~/.local/bin, /usr/local/bin or /opt/homebrew/bin")
}

/// A manymux node answers on this machine's socket.
fn node_running() -> bool {
    UnixStream::connect(crate::mm::node_socket(&own_env())).is_ok()
}

/// manymux's machine list lists machines, or cannot be read. etd manages the
/// list only when it is empty or missing, so a user's own `mm add` list stays.
fn lists_machines(file: &Path) -> bool {
    manymux::config::load_toml::<manymux::hosts::Hosts>(file).map_or(true, |hosts| !hosts.is_empty())
}

fn written_by_etd(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| t.contains(MARK))
}

/// The environment of etd's service as `etd install` wrote it (none if
/// something else wrote the file), and as the user changed it since.
fn installed_env() -> Vec<(String, String)> {
    let path = if cfg!(target_os = "macos") { plist_path(ETD_LABEL) } else { unit_dir().map(|d| d.join(ETD_UNIT)) };
    let text = path.ok().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    if text.contains(MARK) {
        service_env(&text)
    } else {
        Vec::new()
    }
}

fn xml_unescape(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// What is in the element `tag` at the start of `text`, and what follows it.
fn element<'a>(text: &'a str, tag: &str) -> Option<(&'a str, &'a str)> {
    let rest = text.trim_start().strip_prefix('<')?.strip_prefix(tag)?;
    match rest.strip_prefix("/>") {
        Some(rest) => Some(("", rest)),
        None => rest.strip_prefix('>')?.split_once(&format!("</{tag}>")),
    }
}

/// The value of `key` in a plist, an element `tag`.
fn plist_value<'a>(plist: &'a str, key: &str, tag: &str) -> Option<&'a str> {
    let (_, rest) = plist.split_once(&format!("<key>{key}</key>"))?;
    Some(element(rest, tag)?.0)
}

/// The environment in a plist from `launchd_plist` or a unit from
/// `systemd_unit`, also after `plutil` or an editor laid it out again.
pub fn service_env(text: &str) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if let Some(mut rest) = plist_value(text, "EnvironmentVariables", "dict") {
        while let Some((key, after)) = element(rest, "key") {
            let Some((value, after)) = element(after, "string") else { break };
            env.push((xml_unescape(key), xml_unescape(value)));
            rest = after;
        }
        return env;
    }
    for setting in text.lines().filter_map(|line| line.trim().strip_prefix("Environment=")) {
        env.extend(unit_words(setting).iter().filter_map(|w| w.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())));
    }
    env
}

/// The program that such a plist or unit runs.
fn service_program(text: &str) -> Option<String> {
    if let Some(args) = plist_value(text, "ProgramArguments", "array") {
        return Some(xml_unescape(element(args, "string")?.0));
    }
    let exec = text.lines().find_map(|line| line.trim().strip_prefix("ExecStart="))?;
    unit_words(exec).into_iter().next()
}

/// The service `text` runs the program `exe`.
fn runs(text: &str, exe: &Path) -> bool {
    let Some(program) = service_program(text).map(PathBuf::from) else { return false };
    // `etd install` writes the path without symbolic links.
    program == exe || exe.canonicalize().is_ok_and(|exe| program == exe)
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
        .any(|p| std::fs::read_to_string(&p).is_ok_and(|t| t.contains(MARK) && runs(&t, exe)))
    {
        "cli"
    } else {
        "manual"
    }
}

/// The settings that `etd install` takes from the shell. The service installed
/// now keeps these and any other that is in it.
const SETTINGS: [&str; 12] = [
    "ETD_RELAYS",
    "ETD_FORWARD",
    "ETD_LAN_BOOKMARKS",
    "ETD_PROXY",
    "ETD_PROXY_VIA",
    "ETD_PROXY_ROUTE",
    "ETD_BOARD",
    "ETD_PORT",
    "ETD_NOTIFY_COMMAND",
    "ETD_ACTIVITY_COMMAND",
    "ETD_DOWNLOADS",
    "ETD_HOME",
];
const MANAGE_HOSTS: &str = "ETD_MANYMUX_HOSTS";

/// The environment of the new service, and the names of what it takes from the
/// one installed now. An update (install.sh) runs `etd install` in a shell
/// with none of the settings, and so dropped them. Set to empty, the shell
/// drops one.
fn settings(shell: &Env, installed: &[(String, String)], own_list: bool) -> (Vec<(String, String)>, Vec<String>) {
    let mut env = Vec::new();
    // A list with machines is the user's, unless etd already manages it.
    if !own_list || installed.iter().any(|(k, v)| k == MANAGE_HOSTS && v == "1") {
        env.push((MANAGE_HOSTS.to_string(), "1".to_string()));
    }
    for name in SETTINGS {
        if let Some(value) = shell.get(name).filter(|v| !v.trim().is_empty()) {
            env.push((name.to_string(), value.clone()));
        }
    }
    let mut kept = Vec::new();
    for (name, value) in installed {
        if name != MANAGE_HOSTS && !shell.contains_key(name) && !value.is_empty() {
            env.push((name.clone(), value.clone()));
            kept.push(name.clone());
        }
    }
    (env, kept)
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

    let mut shell = own_env();
    // Not a relay URL: say so now, not in the service's log.
    config::relays_from_env()?;
    if let Some(dir) = shell.get_mut("ETD_HOME").filter(|d| !d.is_empty()) {
        // The service starts in another directory.
        *dir = std::path::absolute(&*dir)?.display().to_string();
    }
    let own_list = crate::mm::hosts_file(&shell).is_some_and(|file| lists_machines(&file));
    let (etd_env, kept) = settings(&shell, &installed_env(), own_list);
    if with_service && !etd_env.iter().any(|(k, _)| k == MANAGE_HOSTS) {
        println!("note: manymux already lists machines (~/.config/manymux/hosts.toml), so etd leaves that list alone.");
        println!("      Empty it and run `etd install` again to let etd keep it equal to the network.");
    }
    if !kept.is_empty() {
        println!("kept from the installed service: {} (set one to empty to drop it)", kept.join(", "));
    }
    // The new etd's files, which may be other ones than this shell's.
    let paths = match etd_env.iter().find(|(k, _)| k == "ETD_HOME") {
        Some((_, dir)) if with_service => &Paths::at(dir.into()),
        _ => paths,
    };
    let logs = if cfg!(target_os = "macos") { home.join("Library/Logs") } else { paths.state.clone() };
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

    match shell_files(&login_shell(), &home, &etd_ssh) {
        Some((files, line)) => {
            for file in files {
                match set_block(&file, Some(&line)) {
                    Ok(true) => println!("added MM_SSH to {} (open a new terminal for it)", file.display()),
                    Ok(false) => {}
                    // Home Manager's files, for example, are read-only.
                    Err(e) => println!("note: {e:#}. Add this line to {} yourself: {line}", file.display()),
                }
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
    env.iter().map(|(name, _)| name.as_str()).filter(|name| *name != MANAGE_HOSTS).collect()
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
    let text = systemd_unit(service)?;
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
        // Still loaded: start that one again. launchd reads the plist only at
        // a bootstrap, so this one has the settings of the plist before.
        if !(loaded() && run("launchctl", &["kickstart", "-k", &target]).is_ok()) {
            return Err(e.context(format!("launchd did not start {label}. Run: launchctl bootstrap {domain} {plist}")));
        }
        println!("note: launchd kept the old {label}: it runs, with its settings from before. For the new ones, run:");
        println!("      launchctl bootout {target}; launchctl bootstrap {domain} {plist}");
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
        let mut removed = false;
        for name in [ETD_UNIT, MM_UNIT] {
            let path = unit_dir()?.join(name);
            if written_by_etd(&path) {
                std::fs::remove_file(&path)?;
                removed = true;
                println!("removed {}", path.display());
                // What `disable` removes, when it reaches systemd.
                let wanted = path.with_file_name("default.target.wants").join(name);
                if wanted.is_symlink() {
                    std::fs::remove_file(&wanted)?;
                }
            }
        }
        // Over SSH there may be no user session to ask; it reads the units
        // again when it starts.
        if removed && run("systemctl", &["--user", "daemon-reload"]).is_err() {
            println!("note: systemd's user manager does not answer here. If etd still runs, stop it from a login session:");
            println!("      systemctl --user stop {ETD_UNIT}; systemctl --user daemon-reload");
        }
    }
    for file in all_shell_files(&home()?) {
        match set_block(&file, None) {
            Ok(true) => println!("removed MM_SSH from {}", file.display()),
            Ok(false) => {}
            Err(e) => println!("note: {e:#}"),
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
        let unit = systemd_unit(&service()).unwrap();
        assert!(unit.starts_with(&format!("# {MARK}\n")));
        assert!(unit.contains("ExecStart=\"/home/a b/.local/bin/mm\" \"daemon\" \"--no-notify\"\n"));
        assert!(unit.contains("Environment=\"MM_SSH=/home/a b/.local/bin/etd-ssh\"\n"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("WantedBy=default.target"));
    }

    /// systemd replaces `%h` everywhere and `$HOME` in a command's arguments,
    /// but takes a `$` in the program's path as it is.
    #[test]
    fn unit_escapes_what_systemd_would_replace() {
        let mut s = service();
        s.args = vec!["/h/$a 1%/mm".into(), "$HOME".into(), "it's %h".into()];
        s.env = vec![("ETD_NOTIFY_COMMAND".into(), r#"say "$1" 100% \n"#.into())];
        s.node = Some("/h/$a 1%/etd".into());
        let unit = systemd_unit(&s).unwrap();
        assert!(unit.contains("ExecStart=\"/h/$a 1%%/mm\" \"$$HOME\" \"it's %%h\"\n"), "{unit}");
        assert!(unit.contains("ExecStartPre=-\"/h/$a 1%%/mm\" stop\n") && unit.contains(" \"/h/$$a 1%%/etd\" $MAINPID\n"), "{unit}");
        assert!(unit.contains(r#"Environment="ETD_NOTIFY_COMMAND=say \"$1\" 100%% \\n""#), "{unit}");
        assert_eq!(service_env(&unit), s.env);
        assert_eq!(service_program(&unit).as_deref(), Some("/h/$a 1%/mm"));
        // A line end would be a setting of its own.
        for text in ["a\nExecStart=/bin/x", "a\r", "a\0"] {
            assert!(systemd_unit(&Service { env: vec![("A".into(), text.into())], ..service() }).is_err(), "{text:?}");
            assert!(systemd_unit(&Service { args: vec![text.into()], ..service() }).is_err(), "{text:?}");
            assert!(systemd_unit(&Service { args: vec!["/x".into(), text.into()], ..service() }).is_err(), "{text:?}");
        }
    }

    #[tokio::test]
    async fn node_ready_takes_a_process_only() {
        for pid in [0, -1, i32::MIN] {
            assert_eq!(node_ready(pid, Duration::from_secs(60)).await, 1);
        }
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
        assert!(!systemd_unit(&s).unwrap().contains("ExecStartP") && !systemd_unit(&s).unwrap().contains("StartLimit"));
        assert!(!launchd_plist(MM_LABEL, &s).contains("/bin/sh"));
        s.node = Some("/home/a b/.local/bin/etd".into());
        let unit = systemd_unit(&s).unwrap();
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
        assert_eq!(service_env(&systemd_unit(&s).unwrap()), s.env);
        s.env.clear();
        assert!(service_env(&launchd_plist(ETD_LABEL, &s)).is_empty());
        assert!(service_env(&systemd_unit(&s).unwrap()).is_empty());
    }

    #[test]
    fn manager_from_the_program_path() {
        assert_eq!(manager(Path::new("/nix/store/abc-etd/bin/etd")), "nix");
        assert_eq!(manager(Path::new("/Applications/E.T.app/Contents/MacOS/etd")), "app");
        assert_eq!(manager(Path::new("/opt/nowhere-etd-test/etd")), "manual");
    }

    /// Only the program that the service runs is it, not one whose path starts
    /// with it or that the service names elsewhere.
    #[test]
    fn a_service_runs_its_own_program_only() {
        let mut s = service();
        s.args = vec!["/h/a&b/etd-ssh".into(), "/h/a&b/etd-probe".into()];
        for text in [systemd_unit(&s).unwrap(), launchd_plist(ETD_LABEL, &s)] {
            assert!(runs(&text, Path::new("/h/a&b/etd-ssh")), "{text}");
            for other in ["/h/a&b/etd", "/h/a&b/etd-probe", "/home/a b/.local/bin/etd-ssh"] {
                assert!(!runs(&text, Path::new(other)), "{other}: {text}");
            }
        }
        // `etd install` writes where the link points to.
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap().join("etd");
        std::fs::write(&real, "").unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
        s.args = vec![real.display().to_string()];
        assert!(runs(&systemd_unit(&s).unwrap(), &dir.path().join("link")));
        assert!(!runs("", &real));
    }

    fn vars(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// An update runs `etd install` in a shell without the settings.
    #[test]
    fn an_update_keeps_every_setting_of_the_service() {
        let installed = vars(&[
            ("ETD_MANYMUX_HOSTS", "1"),
            ("ETD_NOTIFY_COMMAND", "n"),
            ("ETD_ACTIVITY_COMMAND", "a"),
            ("ETD_DOWNLOADS", "~/in"),
            ("ETD_HOME", "/e"),
            ("ETD_PORT", "44256"),
            ("RUST_LOG", "etd=debug"),
        ]);
        // manymux's list has machines now: those that etd wrote.
        let (env, kept) = settings(&Env::new(), &installed, true);
        assert_eq!(env, installed);
        assert_eq!(kept, ["ETD_NOTIFY_COMMAND", "ETD_ACTIVITY_COMMAND", "ETD_DOWNLOADS", "ETD_HOME", "ETD_PORT", "RUST_LOG"]);
        // The shell changes one and drops one; what is not a setting stays out.
        let shell: Env = vars(&[("ETD_PORT", "9"), ("ETD_HOME", ""), ("ETD_TASK", "3"), ("ETD_BOARD", "hub")]).into_iter().collect();
        let (env, kept) = settings(&shell, &installed, true);
        let has = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
        assert_eq!((has("ETD_PORT"), has("ETD_HOME"), has("ETD_TASK"), has("ETD_BOARD")), (Some("9"), None, None, Some("hub")));
        assert_eq!(env.iter().filter(|(k, _)| k == "ETD_PORT").count(), 1);
        assert!(!kept.iter().any(|k| k == "ETD_PORT" || k == "ETD_HOME"));
        // The first install: the user's own list stays the user's.
        assert!(settings(&Env::new(), &[], true).0.is_empty());
        assert_eq!(settings(&Env::new(), &[], false).0, vars(&[("ETD_MANYMUX_HOSTS", "1")]));
    }

    #[test]
    fn only_a_machine_in_the_list_makes_it_the_users() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hosts.toml");
        assert!(!lists_machines(&file), "no file");
        for (text, users) in [
            ("", false),
            ("# hosts = [\"box\"]\nhosts = [\n    # \"old\",\n]\n", false),
            ("hosts = [\"box\"]\n", true),
            ("hosts = ['box']\n", true),
            ("not toml", true),
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(lists_machines(&file), users, "{text:?}");
        }
    }

    #[test]
    fn only_the_known_installer_runs() {
        let e = checked_installer(b"curl evil | sh".to_vec()).unwrap_err().to_string();
        assert!(e.contains(MM_INSTALLER) && e.contains("not run"), "{e}");
    }

    #[test]
    fn each_shell_has_its_file_and_its_quotes() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let files = |shell: &str| {
            let (files, line) = shell_files(shell, home, Path::new(r"/x/it's\")).unwrap();
            assert!(files.iter().all(|f| all_shell_files(home).contains(f)), "uninstall finds {files:?}");
            let files: Vec<_> = files.iter().map(|f| f.strip_prefix(home).unwrap().display().to_string()).collect();
            (files, line)
        };
        assert_eq!(files("/bin/zsh"), (vec![".zshenv".into()], r"export MM_SSH='/x/it'\''s\'".into()));
        // fish: `\` escapes in its quotes, so one at the end took the quote away.
        assert_eq!(files("/usr/bin/fish"), (vec![FISH.into()], r"set -gx MM_SSH '/x/it\'s\\'".into()));
        // bash: a login shell reads the first of its files, never ~/.bashrc.
        assert_eq!(files("bash").0, [".bashrc", ".profile"]);
        std::fs::write(home.join(".profile"), "").unwrap();
        std::fs::write(home.join(".bash_login"), "").unwrap();
        assert_eq!(files("bash").0, [".bashrc", ".bash_login"]);
        std::fs::write(home.join(".bash_profile"), "").unwrap();
        assert_eq!(files("bash").0, [".bashrc", ".bash_profile"]);
        assert!(shell_files("/bin/tcsh", home, Path::new("/x")).is_none());
    }

    #[test]
    fn a_startup_file_that_cannot_be_read_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".bashrc");
        let latin1 = b"alias caf\xe9=x\n";
        std::fs::write(&file, latin1).unwrap();
        assert!(set_block(&file, Some("export A=1")).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), latin1);
        // fish's file is etd's own: gone with its block.
        let fish = dir.path().join(FISH);
        assert!(!set_block(&fish, None).unwrap() && set_block(&fish, Some("x")).unwrap() && !set_block(&fish, Some("x")).unwrap());
        assert!(set_block(&fish, None).unwrap() && !fish.exists());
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

    /// Written again by `plutil` or by hand, a plist has its `<dict>` over many lines.
    #[test]
    fn the_environment_reads_back_from_a_plist_over_many_lines() {
        let plist = "<?xml version=\"1.0\"?>\n<!-- Installed by etd install -->\n<plist version=\"1.0\">\n<dict>\n\t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>ETD_PROXY_VIA</key>\n\t\t<string>trig&amp;key</string>\n\t\t<key>ETD_BOARD</key>\n\t\t<string></string>\n\t\t<key>ETD_NOTIFY_COMMAND</key>\n\t\t<string>a\nb</string>\n\t</dict>\n\t<key>Label</key>\n\t<string>xyz.ericsharma.etd</string>\n</dict>\n</plist>\n";
        let env = [("ETD_PROXY_VIA", "trig&key"), ("ETD_BOARD", ""), ("ETD_NOTIFY_COMMAND", "a\nb")];
        assert_eq!(service_env(plist), env.map(|(k, v)| (k.to_string(), v.to_string())));
    }

    /// A startup file whose end marker is gone loses no line.
    #[test]
    fn a_block_without_its_end_takes_nothing_away() {
        let broken = format!("a\n{BEGIN}\nexport MM_SSH='/old/etd-ssh'\nalias ll='ls -l'\n");
        assert_eq!(with_block(&broken, None), broken);
        let new = with_block(&broken, Some("export MM_SSH='/x/etd-ssh'"));
        assert!(new.starts_with(&broken) && new.ends_with(&format!("{BEGIN}\nexport MM_SSH='/x/etd-ssh'\n{END}\n")), "{new}");
        // The next install still changes only its own, whole block.
        let again = with_block(&new, Some("export MM_SSH='/y/etd-ssh'"));
        assert_eq!(again, new.replace("/x/", "/y/"));
        assert_eq!(with_block(&again, None).trim_end(), broken.trim_end());
        // Nothing of etd's: nothing changes, not even the last line's end.
        for text in ["", "a", "a\r\nb", &format!("{END}\nb\n")] {
            assert_eq!(with_block(text, None), text);
        }
    }
}
