use std::io::IsTerminal;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use anyhow::{bail, Context};
use et_proto::network::Kind;
use etd::config::{self, Paths};
use etd::files::printable;
use etd::text::size;
use etd::{network, pair, server, service, tmux};
use iroh::EndpointId;
use tracing_subscriber::EnvFilter;

const USAGE: &str = "\
usage:
  etd                          run the daemon (shows a QR code if no device is in the network yet)
  etd install [--no-service]   run etd as a user service (systemd or launchd) and start it, with
                               the manymux node; --no-service: only manymux (E.T. for macOS)
  etd uninstall                stop and remove the user service
  etd invite [--machine] [--url]
                               invite a phone or tablet (QR code), or with --machine another
                               machine (`etd join …` to run there); valid 10 minutes, one use
  etd join <link> [--name N]   join the network of the machine that made the link
  etd members                  list the network's machines and devices
  etd revoke <name|id>         remove a member everywhere and close its connections
  etd manage <name|id>… [--force]
                               make members managed (a relative's Mac): they reach none of your
                               machines, and a managed machine holds no network key
  etd send <path>… <machine>[:<session>]
                               send files or folders to ~/etd-downloads/ on another machine
                               of the network; prints the paths there
  etd send <path>… <device>    keep a copy here for a phone or tablet of the network, for 7 days,
                               and tell it: it fetches the files from this machine
  etd files                    list the files sent to every machine of the network
  etd files rm <path>…         delete files or folders sent to this machine
  etd expose [<preset|rule>…|off]
                               let members reach ports through this machine, while etd runs (no
                               restart): rules as ETD_FORWARD (`127.0.0.1:47989`, `udp/…`,
                               ranges `47998-48000`) or a preset (`sunshine`); replaces the last
                               list; no argument shows it. Any member can then use them
  etd forward <machine> <preset|tcp:ports|udp:ports>…
                               while this runs, ports on 127.0.0.1 here reach loopback of
                               <machine>, which lets them through with `etd expose`: a preset
                               (`sunshine`: then add the host 127.0.0.1 in Moonlight) or ports
                               (`tcp:80,8000-8001`, `udp:9`, `tcp:8080=80` for another port
                               here). Every user of this machine can use them while it runs
  etd agents                   list the AI agent CLIs here (Claude Code, Codex, Gemini CLI, Grok
                               Build): version, and what E.T. can do with each
  etd agents setup <agent> [--write|--undo]
                               the hooks with which Codex, Gemini CLI or Grok Build (codex,
                               gemini, grok) tell etd that they wait for you: shows them;
                               --write adds them to the agent's own file, --undo removes them
  etd agents managed [on|off]  whether your devices can start a Pi here that has no terminal
                               (off unless you turn it on), and the ones there were; `off` ends
                               those that run; Pi in a terminal stays as it is
  etd agents status            each agent's login, limits and running processes here, as JSON
                               (what the apps' Agents page shows)
  etd logbook                  show what the Logbook sends from here (and keeps, on an archive)
  etd logbook archive on|off   make this machine keep the AI agents' transcripts of the network
  etd logbook report [--refresh]
                               show the last progress report of an archive; --refresh makes
                               a new one with a headless agent (1 to 3 min)
  etd logbook schedule [on|off] the nightly report of an archive (03:00 local; on by default)
  etd logbook keep [all|[<N>d] [<N>GB]]
                               how much an archive keeps: transcripts of the last N days, the
                               newest N GB, or both; older ones are deleted (all unless set)
  etd logbook writer [auto|<agent>|pi <provider> <model>]
                               who writes an archive's reports and findings: claude, codex,
                               gemini or grok (auto: the first one installed); or Pi, never
                               by itself, with a model of `pi --list-models`
  etd logbook redact [on|off|archive]
                               take known secrets out of the prompts of the reports and of
                               what is sent to a session (on, the default); archive: also out
                               of new lines in the archive
  etd logbook overview [--json]
                               one line set per transcript of an archive: headline, last
                               prompt, last reply (et-ios PLAN-logbook-v2 A1)
  etd meta signals             the friction signals found in an archive's transcripts (A2)
  etd meta drift               the agent instruction files that differ between machines (A3)
  etd meta run [--refresh]     the meta agent's last findings; --refresh makes new ones (A4)
  etd meta schedule on|off     a nightly meta agent run on this archive (A5)
  etd board | task | tell | inbox | autopilot | machines | agent
                               the Board: tasks and messages for you and the AI agents of the
                               network (et-ios docs/PLAN-board.md), Autopilot: idle machines
                               take approved tasks (PLAN-autopilot.md), `etd machines`: what
                               each machine can do, and `etd agent`: an agent starts another
                               one and gets its answer; `etd task help` for more
  etd lock run <name> -- <command>
                               one agent at a time on a shared resource (mac-mini/xcode,
                               trigkey/deploy): waits for the lock on the Board, runs the
                               command, gives the lock back; `etd lock help` for more
  etd check [--name N] -- <command> [args…]
                               runs a check (build, tests, lint) and records its result on this
                               exact state of the checkout: a commit of it has the check in the
                               owner's review; `etd check help` for more
  etd slot take|free|list      a checkout for each agent at work, which stays for the next one
                               (~/<repo>-slot-<n>); `etd slot help` for more
  etd repos [sync|fix]         keeps each repository level on all your machines: how far each
                               checkout is from origin; `etd repos help` for more
  etd move [--dry-run] [--repo <folder>] [<machine>/]<session> <machine>
                               a Claude Code session goes on on another machine after its current
                               turn, in a new worktree there, with its commits, uncommitted
                               changes and new files; the files on the old machine stay.
                               --dry-run: only says what it would do; `etd move help` for more
  etd hook install|uninstall   Claude Code hooks that show the Board to each agent and report its
                               state (in ~/.claude/settings.json; other hooks stay)
  etd status [--json]         show the daemon's id, addresses, and connected members
  etd id                       print this machine's endpoint id
  etd --version                print the version of this program
  etd version [--json]         its version and the commit it was built from
  etd pair [--url]             the same as `etd invite` (a device)
  etd allow <id> [name]        add a device without a QR code (for tests)

files: $ETD_HOME, else ~/.config/etd and ~/.local/state/etd
       (macOS: ~/Library/Application Support/etd)";

/// `$ETD_LOG_FILE`, opened to append, for its owner only: the log names
/// machines and sessions. A leading `~/` means the home directory (a login
/// item's plist cannot know it).
fn log_file() -> anyhow::Result<Option<std::fs::File>> {
    let Some(path) = std::env::var("ETD_LOG_FILE").ok().filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    let path = match path.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().context("no home directory")?.join(rest),
        None => path.into(),
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    if file.metadata()?.is_file() {
        // One that an older etd made; not fatal, as in `DaemonLock::take`.
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    Ok(Some(file))
}

/// `etd status --json`, for E.T. for macOS: whether etd runs, who manages
/// it, and this machine's network.
fn status_json(paths: &Paths) -> anyhow::Result<String> {
    let mut out = serde_json::json!({ "running": false });
    if let Some(s) = config::running_status(paths)? {
        let manager = s.exe.as_deref().map(|e| service::manager(std::path::Path::new(e)));
        out = serde_json::json!({
            "running": true,
            "pid": s.pid,
            "version": s.version,
            // null: built without one, or an etd before Board #394.
            "revision": s.revision,
            "id": s.addr.id.to_string(),
            "host": s.host_name,
            "exe": s.exe,
            "manager": manager.unwrap_or("unknown"),
            "connected": s.connected,
        });
    }
    if let Some(signed) = network::load(paths)? {
        let members: Vec<_> = signed
            .network
            .members()
            .map(|m| {
                serde_json::json!({ "name": m.name.to_string(), "kind": kind_word(m.kind), "managed": m.managed, "id": m.id.to_string() })
            })
            .collect();
        out["network"] = serde_json::json!({ "name": signed.network.name.to_string(), "members": members });
    }
    Ok(serde_json::to_string_pretty(&out)?)
}

/// `etd version --json`: this program's version and the commit it was built
/// from (null: unknown). E.T. for macOS compares it with `etd status --json`.
fn version_json() -> anyhow::Result<String> {
    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "revision": etd::revision::this(),
    }))?)
}

const NO_REVISION: &str = "unknown (built without git or ETD_REVISION, or by an etd that does not say it)";

fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Machine => "machine",
        Kind::Device => "device",
    }
}

/// "machine", "device", or with ", managed" (plans/003).
fn member_word(m: &et_proto::network::Member<'_>) -> String {
    if m.managed {
        format!("{}, managed", kind_word(m.kind))
    } else {
        kind_word(m.kind).to_string()
    }
}

/// The first etd that knows managed members (plans/003). An older etd or app
/// cannot read a document that has one.
const MANAGED_SINCE: (u32, u32, u32) = (0, 0, 38);

/// `0.0.38` of `0.0.38`, `0.0.38-rc1` and `0.0.38+build`.
fn version_triple(v: &str) -> Option<(u32, u32, u32)> {
    let mut parts = v.trim().split(['-', '+']).next()?.split('.').map(|p| p.parse::<u32>().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// `etd join` while no etd runs that can do it: with an endpoint for this
/// alone.
async fn join_without_etd(paths: &Paths, url: &str, name: &str) -> anyhow::Result<et_proto::network::Signed> {
    let key = config::load_or_create_key(&paths.key())?;
    // This machine's relays ($ETD_RELAYS, or the running etd's); a
    // ticket with its own relays carries them, so it is reached either way.
    let mut relays = config::relays_for_command(paths)?;
    if relays.is_empty() {
        let ticket = et_proto::Ticket::from_url(url)?;
        relays = ticket.addr.relay_urls().filter(|u| !et_proto::relays::is_n0(u)).cloned().collect();
    }
    let endpoint = et_proto::relays::builder(&relays).secret_key(key).bind().await?;
    let joined = network::join(&endpoint, paths, url, name).await;
    endpoint.close().await;
    joined
}

/// `etd manage <who>… [--force]`: makes members managed (plans/003). Every
/// other machine must run an etd that reads managed members first: each is
/// asked its version through the running etd (`ExecOn`), and one that is
/// older or does not answer stops the change, unless `--force`.
async fn manage(paths: &Paths, args: &[&str]) -> anyhow::Result<()> {
    let force = args.contains(&"--force");
    let who: Vec<&str> = args.iter().copied().filter(|a| *a != "--force").collect();
    if who.is_empty() {
        bail!("{USAGE}");
    }
    let me = config::load_or_create_key(&paths.key())?.public();
    let signed = network::load(paths)?.context("no network yet; start etd once")?;
    if network::load_key(paths)?.is_none() {
        bail!("this machine has no network key; run `etd manage` on a machine that has it");
    }
    let socket = etd::local::socket_path(paths);
    // All at once: a machine that is off takes the whole time limit.
    let asked = n0_future::join_all(signed.network.machines().filter(|m| m.id != me).map(|m| {
        let asked = async {
            let mut stream = tokio::net::UnixStream::connect(&socket)
                .await
                .with_context(|| format!("etd is not running here ({})", socket.display()))?;
            let script = r#"printf '%s' "$ETD_VERSION""#.to_string();
            etd::local::send(&mut stream, &et_proto::Request::ExecOn { host: m.name.to_string(), script }).await?;
            match etd::local::receive::<_, et_proto::Response>(&mut stream).await?.context("etd closed the connection")? {
                et_proto::Response::ExecResult { output, .. } => Ok(String::from_utf8_lossy(&output).trim().to_string()),
                et_proto::Response::Error(e) => bail!("{e}"),
                other => bail!("unexpected answer: {other:?}"),
            }
        };
        async move { (m.name, tokio::time::timeout(std::time::Duration::from_secs(20), asked).await) }
    }))
    .await;
    let mut behind = Vec::new();
    for (name, version) in asked {
        match version {
            Ok(Ok(v)) if version_triple(&v).is_some_and(|t| t >= MANAGED_SINCE) => println!("  {name:<20} etd {v}"),
            Ok(Ok(v)) => behind.push(format!("{name}: etd {}", if v.is_empty() { "older than 0.0.38" } else { &v })),
            Ok(Err(e)) => behind.push(format!("{name}: {e:#}")),
            Err(_) => behind.push(format!("{name}: no answer in 20 s")),
        }
    }
    if !behind.is_empty() && !force {
        bail!(
            "every machine must run etd 0.0.38 or newer first, or it can no longer read the network:\n  {}\n\
             Update them (or run again with --force if you know they are new).",
            behind.join("\n  ")
        );
    }
    let made = network::manage(paths, me, &who)?;
    if made.is_empty() {
        println!("nothing changed: already managed");
        return Ok(());
    }
    for (id, name) in &made {
        println!("managed {name} ({id})");
    }
    println!(
        "They reach none of your machines now, and a managed machine holds no network key.\n\
         The E.T. apps on your devices must be 0.0.38 or newer to read the network.\n\
         To undo: `etd revoke` the member, then invite it again."
    );
    Ok(())
}

/// `etd forward`: the daemon holds the listeners while this runs.
async fn forward(paths: &Paths, to: &str, words: &[&str]) -> anyhow::Result<()> {
    let ports = etd::listen::ports(words)?;
    let socket = etd::local::socket_path(paths);
    let mut stream =
        tokio::net::UnixStream::connect(&socket).await.with_context(|| format!("etd is not running here ({})", socket.display()))?;
    etd::local::send(&mut stream, &et_proto::Request::Forward { to: to.to_string(), ports }).await?;
    loop {
        let reply = etd::local::receive::<_, et_proto::Response>(&mut stream).await?;
        match reply.context("etd closed the connection (an etd here older than `etd forward`?)")? {
            et_proto::Response::Forwarding { ports } => {
                println!("{to}: {} → 127.0.0.1 here", etd::listen::describe(&ports));
                if words.contains(&"sunshine") {
                    println!("In Moonlight, add the host 127.0.0.1.");
                }
                println!("Ctrl-C stops the forward.");
            }
            et_proto::Response::ForwardLog(line) => eprintln!("{line}"),
            et_proto::Response::Error(e) => bail!("{e}"),
            other => bail!("unexpected answer {other:?}"),
        }
    }
}

/// `<machine>[:<session>]`.
fn send_target(target: &str) -> anyhow::Result<(String, Option<String>)> {
    let (machine, session) = match target.split_once(':') {
        Some((machine, session)) => (machine, Some(session)),
        None => (target, None),
    };
    if machine.is_empty() || session == Some("") {
        bail!("{target:?}: expected <machine> or <machine>:<session>");
    }
    Ok((machine.to_string(), session.map(String::from)))
}

/// How much of `total` is done, 0 to 100. The numbers come from another machine.
fn percent(done: u64, total: u64) -> u64 {
    if total == 0 {
        return 100;
    }
    (u128::from(done) * 100 / u128::from(total)).min(100) as u64
}

/// `etd send <path>… <machine>[:<session>]` (or a device), through the running etd.
async fn send(paths: &Paths, args: &[&str]) -> anyhow::Result<()> {
    let (target, files) = args.split_last().context(USAGE)?;
    let (to, session) = send_target(target)?;
    let files = files
        .iter()
        .map(|f| std::path::Path::new(f).canonicalize().map(|p| p.display().to_string()).with_context(|| f.to_string()))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let socket = etd::local::socket_path(paths);
    let mut stream =
        tokio::net::UnixStream::connect(&socket).await.with_context(|| format!("etd is not running here ({})", socket.display()))?;
    etd::local::send(&mut stream, &et_proto::Request::Send { paths: files, to: to.clone(), session: session.clone() }).await?;
    let show = std::io::stderr().is_terminal();
    loop {
        match etd::local::receive::<_, et_proto::Response>(&mut stream).await?.context("etd closed the connection")? {
            et_proto::Response::Progress { done, total } => {
                if show {
                    let pct = percent(done, total);
                    eprint!("\r{to}: {pct:>3}%  {:.1} / {:.1} MB ", done as f64 / 1e6, total as f64 / 1e6);
                }
            }
            et_proto::Response::Delivered { paths, typed } => {
                if show {
                    eprintln!();
                }
                if paths.is_empty() {
                    let days = etd::inbox::KEEP / etd::retention::DAY;
                    println!("ready for {to}: it can fetch this from here for {days} days");
                }
                for path in paths {
                    println!("{}", printable(&path));
                }
                if let (Some(session), false) = (session, typed) {
                    eprintln!("(not typed into {to}:{session}: no such manymux session there, or see etd's log on {to})");
                }
                return Ok(());
            }
            et_proto::Response::Error(e) => {
                if show {
                    eprintln!();
                }
                bail!("{e}")
            }
            other => bail!("unexpected answer: {other:?}"),
        }
    }
}

/// `etd files`: what every machine of the network has received.
async fn files(paths: &Paths) -> anyhow::Result<()> {
    let socket = etd::local::socket_path(paths);
    let mut stream =
        tokio::net::UnixStream::connect(&socket).await.with_context(|| format!("etd is not running here ({})", socket.display()))?;
    etd::local::send(&mut stream, &et_proto::Request::Shared).await?;
    let list = match etd::local::receive::<_, et_proto::Response>(&mut stream).await?.context("etd closed the connection")? {
        et_proto::Response::SharedList(list) => list,
        et_proto::Response::Error(e) => bail!("{e}"),
        other => bail!("unexpected answer: {other:?}"),
    };
    if list.is_empty() {
        println!("no files yet; send some with `etd send <path> <machine>`");
        return Ok(());
    }
    println!("{:<8} {:<12} {:<14} {:>9}  PATH", "WHEN", "MACHINE", "FROM", "SIZE");
    for item in list {
        let (when, size) = (ago(item.received), size(item.size));
        let path = printable(&item.path) + if item.is_dir { "/" } else { "" };
        println!("{when:<8} {:<12} {:<14} {size:>9}  {path}", item.machine, item.from);
    }
    Ok(())
}

/// `etd files rm <path>…`, through the running etd.
async fn remove_files(paths: &Paths, files: &[&str]) -> anyhow::Result<()> {
    let socket = etd::local::socket_path(paths);
    for file in files {
        // The daemon runs in another folder. Not `canonicalize`: of a link,
        // the link goes.
        let path = std::path::absolute(file)?.to_str().context("not a UTF-8 path")?.to_string();
        let mut stream =
            tokio::net::UnixStream::connect(&socket).await.with_context(|| format!("etd is not running here ({})", socket.display()))?;
        etd::local::send(&mut stream, &et_proto::Request::Unshare { path: path.clone() }).await?;
        match etd::local::receive::<_, et_proto::Response>(&mut stream).await?.context("etd closed the connection")? {
            et_proto::Response::Pong => println!("deleted {}", printable(&path)),
            et_proto::Response::Error(e) => bail!("{e}"),
            other => bail!("unexpected answer: {other:?}"),
        }
    }
    Ok(())
}

fn ago(at: u64) -> String {
    etd::text::span(config::now_secs().saturating_sub(at))
}

/// `etd logbook report [--refresh]`: the report in short.
async fn logbook_report(paths: &Paths, refresh: bool) -> anyhow::Result<()> {
    etd::logbook::on_an_archive(paths)?;
    let env = tmux::login_env().await;
    let Some(r) = etd::logbook::watcher::cli(paths, &env, refresh).await? else {
        println!("No report yet: etd logbook report --refresh");
        return Ok(());
    };
    println!("Report {}, {}: {} project(s)", r.id, ago(r.taken), r.projects.len());
    for p in &r.projects {
        println!("\n{} [{}] ({})\n  goal: {}", p.name, p.id, p.status, p.goal);
        for line in &p.done {
            println!("  done: {line}");
        }
        println!("  {}", if p.now.is_empty() { &p.progress } else { &p.now });
        for m in &p.sessions {
            println!("  - {}: {}", m.key, m.role);
        }
        for step in &p.next {
            println!("  next: {step}");
        }
    }
    if !r.unassigned.is_empty() {
        println!("\nunassigned: {}", r.unassigned.join(", "));
    }
    for p in &r.proposals {
        println!("\nproposal ({}): {}\n  why: {}", p.kind, p.detail, p.why);
    }
    Ok(())
}

/// `etd logbook`: what this machine sends, and what it keeps if it is an
/// archive.
/// `etd agents`: what E.T.'s Agents page shows for this machine.
async fn agents() -> anyhow::Result<()> {
    let info = etd::agents::look(&tmux::login_env().await).await;
    let profiles = et_proto::agents::builtin();
    let yes = |b: bool| if b { "yes" } else { "no" };
    println!("{:<16} {:<10} {:<11} {:<7} alerts", "agent", "version", "transcript", "state");
    for agent in &info.agents {
        let name = profiles.iter().find(|p| p.id == agent.id).map_or(agent.id.as_str(), |p| p.name.as_str());
        let version = match agent.version.as_deref() {
            None => "-",
            Some("") => "?",
            Some(v) => v,
        };
        if agent.version.is_none() {
            println!("{name:<16} {version:<10} not installed");
            continue;
        }
        println!("{name:<16} {version:<10} {:<11} {:<7} {}", yes(agent.transcript), agent.state, yes(agent.alerts));
    }
    for hint in info.agents.iter().filter(|a| a.version.is_some()).filter_map(|a| a.setup_hint.as_deref()) {
        println!("  {hint}");
    }
    Ok(())
}

fn logbook_status(paths: &Paths) -> anyhow::Result<()> {
    use etd::logbook::{self, store::Store, Status};
    let archive = logbook::settings(paths).archive;
    let running = config::running_status(paths)?.is_some();
    let status: Option<Status> = if running { config::read_json(&paths.logbook_status())? } else { None };
    match &status {
        None => println!("sending     etd is not running"),
        Some(s) => {
            println!("archives    {}", if s.archives.is_empty() { "none".into() } else { s.archives.join(", ") });
            if let Some(note) = &s.note {
                println!("note        {note}");
            }
            println!("sending     {} transcript(s)", s.transcripts.len());
            for t in &s.transcripts {
                let sent: Vec<String> = t.sent.iter().map(|(name, done)| format!("{name} {}%", percent(*done, t.size))).collect();
                let paused = if t.paused { "  (not recorded)" } else { "" };
                println!("  {:<12} {:.8}  {:<5} {:>9}  {}{paused}", t.mm_session, t.session_id, t.status, size(t.size), sent.join(", "));
            }
        }
    }
    if !archive {
        println!("archive     no (etd logbook archive on)");
        return Ok(());
    }
    let entries = Store::read_entries(&paths.logbook())?;
    let total: u64 = entries.iter().map(|e| e.bytes).sum();
    println!("archive     yes: {} transcript(s), {} in {}", entries.len(), size(total), paths.logbook().display());
    let mut machines: std::collections::BTreeMap<&str, (usize, u64, u64)> = Default::default();
    for e in &entries {
        let m = machines.entry(&e.machine).or_default();
        m.0 += 1;
        m.1 += e.bytes;
        m.2 = m.2.max(e.last);
    }
    for (machine, (count, bytes, last)) in machines {
        println!("  {machine:<12} {count:>4} transcript(s) {:>9}  last {}", size(bytes), ago(last));
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("etd=info"));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let daemon = matches!(args.first().map(String::as_str), None | Some("run"));
    // A login item (E.T. for macOS) has no place for stderr. A command has: it
    // says there what went wrong, also with the daemon's setting in its shell.
    let log = if daemon { log_file()? } else { None };
    match log {
        Some(file) => tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false).with_writer(std::sync::Mutex::new(file)).init(),
        None => tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init(),
    }
    let paths = Paths::from_env()?;
    if !daemon {
        // A command, not the daemon: end quietly when the reader of its
        // output goes away (`etd status | head`), as other CLI tools do.
        // SAFETY: done before any thread writes to a pipe.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        // release.yml compares this with the tag before it publishes.
        ["--version" | "-V"] => {
            println!("etd {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ["version"] => {
            println!("etd {}", env!("CARGO_PKG_VERSION"));
            println!("revision {}", etd::revision::this().unwrap_or(NO_REVISION));
            Ok(())
        }
        ["version", "--json"] => {
            println!("{}", version_json()?);
            Ok(())
        }
        [] | ["run"] => {
            let key = config::load_or_create_key(&paths.key())?;
            // The out-of-the-box path: run `etd` by hand, scan, done.
            let alone = network::load(&paths)?.is_none_or(|s| s.network.members().count() <= 1);
            let show_pairing = alone && config::load_clients(&paths)?.is_empty() && std::io::stdout().is_terminal();
            server::run(paths, key, show_pairing).await
        }
        [cmd @ ("invite" | "pair"), rest @ ..] => {
            let mut kind = Kind::Device;
            let mut url_only = false;
            for arg in rest {
                match *arg {
                    "--machine" if *cmd == "invite" => kind = Kind::Machine,
                    "--url" => url_only = true,
                    _ => bail!("{USAGE}"),
                }
            }
            let status = pair::status_with_addr(&paths, pair::ADDR_WAIT).await?;
            pair::print(&paths, &status.addr, &status.host_name, kind, url_only)
        }
        ["install"] => service::install(&paths, true),
        ["install", "--no-service"] => service::install(&paths, false),
        ["uninstall"] => service::uninstall(),
        // For manymux.service, not for people: not in the usage text.
        ["node-ready", pid] => {
            let pid = pid.parse().ok().filter(|pid| *pid > 0).context("etd node-ready <pid>: a process id")?;
            std::process::exit(service::node_ready(pid, std::time::Duration::from_secs(10)).await)
        }
        ["join", url, rest @ ..] => {
            let name = match rest {
                [] => network::machine_name(),
                ["--name", name] => name.to_string(),
                _ => bail!("{USAGE}"),
            };
            let signed = match etd::local::join(&etd::local::socket_path(&paths), url, &name).await? {
                Some(signed) => signed,
                None => join_without_etd(&paths, url, &name).await?,
            };
            println!("joined the network {} as {name}", signed.network.name);
            for m in signed.network.members() {
                println!("  {:<20} {}", m.name, member_word(&m));
            }
            // The running etd's service may have the setting; the shell has not.
            let own = signed.network.relays();
            if !own.is_empty() && config::relays_for_command(&paths)?.is_empty() {
                let list: Vec<&str> = own.iter().map(|u| u.as_str()).collect();
                println!(
                    "\nThe network's machines use their own relays. Give this machine's etd the same setting:\n  ETD_RELAYS={}",
                    list.join(",")
                );
            }
            if config::running_status(&paths)?.is_none() {
                println!("\netd is not running here. Start its service (it reads the new network when it starts),\nor install one with `etd install`, or run `etd` in a terminal.");
            }
            Ok(())
        }
        [cmd @ ("members" | "clients")] => {
            let _ = cmd;
            let signed = network::load(&paths)?.context("no network yet; start etd once")?;
            let me = config::load_or_create_key(&paths.key())?.public();
            println!("network {} ({})", signed.network.name, signed.network.key.fmt_short());
            for m in signed.network.members() {
                let here = if m.id == me { "  (this machine)" } else { "" };
                println!("  {:<20} {:<8} {}{here}", m.name, member_word(&m), m.id);
            }
            Ok(())
        }
        ["revoke", who @ ..] if !who.is_empty() => {
            let me = config::load_or_create_key(&paths.key())?.public();
            for (id, name) in network::revoke(&paths, me, &who.join(" "))? {
                println!("revoked {name} ({id})");
            }
            println!("Every machine of the network closes its connections within seconds of hearing it.");
            Ok(())
        }
        ["manage", rest @ ..] => manage(&paths, rest).await,
        [cmd @ ("board" | "task" | "tell" | "inbox" | "autopilot" | "machines" | "agent"), rest @ ..] => {
            etd::board::cli(&paths, cmd, rest).await
        }
        ["lock", rest @ ..] => etd::lock::cli(&paths, rest).await,
        ["check", rest @ ..] => etd::check::cli(&paths, rest).await,
        ["move", rest @ ..] => etd::moves::cli(&paths, rest).await,
        // Run by `etd move`, not by people: not in the usage text.
        ["move-in", rest @ ..] => etd::moves::cli_in(&paths, rest).await,
        ["move-out", rest @ ..] => etd::moves::cli_out(&paths, rest).await,
        // Run by Accept's merge, not by people.
        ["plan-done", rest @ ..] => etd::plans::done_cli(rest),
        ["slot", rest @ ..] => etd::board::slot_cli(rest).await,
        ["repos", rest @ ..] => etd::repos::cli(&paths, rest).await,
        // Run by Claude Code: never an error, whatever happens.
        ["hook", "claude"] => {
            etd::hook::claude(&paths).await;
            // Now: a file or a git that does not answer must not hold claude.
            std::process::exit(0)
        }
        // Run by those agents.
        ["hook", "codex" | "gemini" | "grok"] => {
            etd::hook::others::report(&paths).await;
            std::process::exit(0)
        }
        ["hook", "wake", session] => etd::hook::wake(session).await,
        ["hook", "end", session, above] => etd::hook::end(session, above).await,
        ["hook", "install"] => etd::hook::install(true),
        ["hook", "uninstall"] => etd::hook::install(false),
        ["status", "--json"] => {
            println!("{}", status_json(&paths)?);
            Ok(())
        }
        ["status"] => {
            let Some(s) = config::running_status(&paths)? else {
                println!("etd is not running");
                return Ok(());
            };
            println!("running     pid {}, etd {}", s.pid, s.version);
            println!("revision    {}", s.revision.as_deref().unwrap_or(NO_REVISION));
            println!("host        {}", s.host_name);
            println!("id          {}", s.addr.id);
            for url in s.addr.relay_urls() {
                println!("relay       {url}");
            }
            println!(
                "relays      {}",
                if s.relays.is_empty() {
                    "n0's (ETD_RELAYS not set)".into()
                } else {
                    format!("own ({}), n0's address lookup; n0's relays only while none of yours answers", s.relays.len())
                }
            );
            println!("forward     {}", if s.forward.is_empty() { "off (ETD_FORWARD not set)".into() } else { s.forward.join(", ") });
            println!("exposed     {}", if s.exposed.is_empty() { "nothing (etd expose)".into() } else { s.exposed.join(", ") });
            println!("proxy       {}", s.proxy.as_deref().unwrap_or("off (ETD_PROXY not set)"));
            for ip in s.addr.ip_addrs() {
                println!("direct      {ip}");
            }
            println!("tmux        {}", s.tmux);
            if let Some(signed) = network::load(&paths)? {
                let machines = signed.network.machines().count();
                let all = signed.network.members().count();
                println!("network     {}: {machines} machine(s), {} device(s)", signed.network.name, all - machines);
            }
            println!("connected   {}", if s.connected.is_empty() { "none".into() } else { s.connected.join(", ") });
            Ok(())
        }
        ["id"] => {
            println!("{}", config::load_or_create_key(&paths.key())?.public());
            Ok(())
        }
        ["allow", id, rest @ ..] => {
            let id: EndpointId = id.parse().context("not an endpoint id")?;
            let name = if rest.is_empty() { id.fmt_short().to_string() } else { rest.join(" ") };
            let me = config::load_or_create_key(&paths.key())?.public();
            network::ensure(&paths, me, &network::machine_name())?;
            network::admit(&paths, me, id, &name, Kind::Device)?;
            println!("allowed {name} ({id})");
            Ok(())
        }
        ["expose", rest @ ..] => etd::expose::cli(&paths, rest),
        ["forward", to, rest @ ..] if !rest.is_empty() => forward(&paths, to, rest).await,
        ["send", rest @ ..] if rest.len() >= 2 => send(&paths, rest).await,
        ["files"] => files(&paths).await,
        ["files", "rm", rest @ ..] if !rest.is_empty() => remove_files(&paths, rest).await,
        ["agents"] => agents().await,
        ["agents", "setup", agent, how @ ..] if how.len() < 2 => {
            etd::hook::others::setup(agent, how.first().copied(), &tmux::login_env().await)
        }
        ["agents", "managed", how @ ..] if how.len() < 2 => {
            etd::live::managed_cli(&paths, &tmux::login_env().await, how.first().copied()).await
        }
        ["agents", "status"] => {
            let status = etd::agentstatus::status(&tmux::login_env().await, &[]).await;
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        ["logbook"] => logbook_status(&paths),
        ["logbook", "report"] => logbook_report(&paths, false).await,
        ["logbook", "report", "--refresh"] => logbook_report(&paths, true).await,
        ["logbook", "schedule"] => etd::logbook::watcher::schedule_cli(&paths, None),
        ["logbook", "schedule", on @ ("on" | "off")] => etd::logbook::watcher::schedule_cli(&paths, Some(*on == "on")),
        ["logbook", "keep", rest @ ..] => {
            etd::logbook::on_an_archive(&paths)?;
            etd::logbook::options::keep_cli(&paths, rest)
        }
        ["logbook", "redact"] => etd::logbook::options::redact_cli(&paths, None),
        ["logbook", "redact", to] => etd::logbook::options::redact_cli(&paths, Some(to)),
        ["logbook", "writer", rest @ ..] => etd::logbook::options::writer_cli(&paths, &etd::tmux::login_env().await, rest).await,
        ["logbook", "overview"] => etd::logbook::overview::cli(&paths, false).await,
        ["logbook", "overview", "--json"] => etd::logbook::overview::cli(&paths, true).await,
        ["meta", "signals"] => etd::logbook::signals::cli(&paths).await,
        ["meta", "drift"] => etd::agentcfg::drift_cli(&paths).await,
        ["meta", "run"] => etd::meta::cli(&paths, false).await,
        ["meta", "run", "--refresh"] => etd::meta::cli(&paths, true).await,
        ["meta", "schedule", on @ ("on" | "off")] => etd::meta::schedule_cli(&paths, *on == "on").await,
        ["logbook", "archive", on @ ("on" | "off")] => {
            let archive = *on == "on";
            etd::logbook::save_settings(&paths, &etd::logbook::Settings { archive, ..etd::logbook::settings(&paths) })?;
            if archive {
                println!("This machine is now a Logbook archive: the machines of the network send it the");
                println!("transcripts of the AI agents in their manymux sessions within a minute.");
                println!("They go to {}", paths.logbook().display());
            } else {
                println!("This machine is no longer a Logbook archive. What it has stays in {}", paths.logbook().display());
            }
            Ok(())
        }
        ["-h" | "--help" | "help"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_names_a_machine_and_perhaps_a_session() {
        assert_eq!(send_target("mac").unwrap(), ("mac".into(), None));
        assert_eq!(send_target("mac:my work:2").unwrap(), ("mac".into(), Some("my work:2".into())));
        for bad in ["mac:", ":work", ":", ""] {
            assert!(send_target(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn percent_of_any_size() {
        assert_eq!([percent(0, 0), percent(1, 3), percent(3, 3), percent(9, 3)], [100, 33, 100, 100]);
        assert_eq!(percent(u64::MAX / 2, u64::MAX), 49);
    }

    #[test]
    fn a_release_candidate_has_a_version() {
        for v in ["0.0.38", " 0.0.38\n", "0.0.38-rc1", "0.0.38+abc.1"] {
            assert_eq!(version_triple(v), Some((0, 0, 38)), "{v:?}");
        }
        assert_eq!(version_triple("0.0"), None);
        assert_eq!(version_triple(""), None);
    }
}
