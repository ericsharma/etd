//! etd-probe: a small et/1 client for testing etd without the app.
use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use et_proto::{read_frame, write_frame, ControlFrame, Request, Response, Target, Ticket, ALPN};
use etd::config::{self, Paths};
use iroh::endpoint::{presets, Connection, QuicTransportConfig, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const USAGE: &str = "\
usage: etd-probe [--relay-only | --local] <command>
  id                              print this probe's endpoint id
  pair <et://pair link> [name]    pair this probe with the etd that made the link
  hello <etd-id>                  print host info
  ping <etd-id>                   one request round trip
  sessions <etd-id>               list tmux sessions
  exec <etd-id> <script>          run a shell script, print output and exit code
  machines <etd-id>               the machines manymux there watches
  exec-on <etd-id> <host> <script> run a shell script on one of those machines
  upload <etd-id> <file> <path>   upload a local file to a path in the remote home
  attach <etd-id> <session>       print tmux -C output; stdin lines are tmux commands
  bench <etd-id> <session> [n]    time n tmux command round trips (default 20)

--local: no relay and no lookup, only 127.0.0.1 and the port of the etd that runs with the
same files (the release smoke test, scripts/release-smoke).

The probe key is probe.key next to etd's files ($ETD_HOME or the config directory).";

const CONNECT_LIMIT: Duration = Duration::from_secs(30);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let relay_only = args.first().is_some_and(|a| a == "--relay-only");
    let local = args.first().is_some_and(|a| a == "--local");
    if relay_only || local {
        args.remove(0);
    }
    let paths = Paths::from_env()?;
    let key = config::load_or_create_key(&paths.config.join("probe.key"))?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // Before the connection: a wrong count is said at once.
    let rounds = match args.as_slice() {
        ["bench", _, _, n] => n.parse::<NonZeroU32>().context("bench: n is a number from 1")?,
        _ => NonZeroU32::new(20).expect("not 0"),
    };
    let (command, addr, ticket, rest) = match args.as_slice() {
        ["id"] => {
            println!("{}", key.public());
            return Ok(());
        }
        ["pair", url, rest @ ..] => {
            let ticket = Ticket::from_url(url)?;
            ("pair", ticket.addr.clone(), Some(ticket), rest)
        }
        // The machine's relays from the network document, if they are listed.
        [command, id, rest @ ..] => {
            (*command, etd::network::addr_of(&paths, id.parse::<EndpointId>().context("not an endpoint id")?), None, rest)
        }
        _ => bail!("{USAGE}"),
    };

    let start = Instant::now();
    let transport = QuicTransportConfig::builder()
        .keep_alive_interval(Duration::from_secs(5))
        .max_idle_timeout(Some(Duration::from_secs(30).try_into()?))
        .build();
    // Own relays: a ticket's (when they are not n0's), else $ETD_RELAYS or
    // the running etd's. None: n0's, as etd.
    let from_ticket: Vec<_> = addr.relay_urls().filter(|u| !et_proto::relays::is_n0(u)).cloned().collect();
    let relays = if from_ticket.is_empty() { config::relays_for_command(&paths)? } else { from_ticket };
    let (endpoint, addr) = if local {
        let addr = local_addr(&paths, addr.id)?;
        (Endpoint::builder(presets::Minimal).secret_key(key).transport_config(transport).bind().await?, addr)
    } else {
        let builder = et_proto::relays::builder(&relays).secret_key(key).transport_config(transport);
        let builder = if relay_only { builder.clear_ip_transports() } else { builder };
        (builder.bind().await?, addr)
    };
    let bound = start.elapsed();
    let connect = tokio::time::timeout(CONNECT_LIMIT, endpoint.connect(addr, ALPN));
    let conn = connect.await.with_context(|| format!("no connection in {CONNECT_LIMIT:?}"))?.context("connect")?;
    eprintln!("bind {:?}, connect {:?}, path: {}", bound, start.elapsed() - bound, path(&conn));

    match (command, rest) {
        ("pair", name) => {
            let ticket = ticket.expect("pair has a ticket");
            let device_name = if name.is_empty() { "etd-probe".into() } else { name.join(" ") };
            println!("{:?}", call(&conn, Request::Pair { secret: ticket.secret, device_name }).await?);
        }
        ("hello", []) => println!("{:#?}", call(&conn, Request::Hello { app: "etd-probe".into() }).await?),
        ("ping", []) => {
            let t = Instant::now();
            println!("{:?} in {:?}", call(&conn, Request::Ping).await?, t.elapsed());
        }
        ("sessions", []) => println!("{:#?}", call(&conn, Request::ListSessions).await?),
        ("machines", []) => println!("{:?}", call(&conn, Request::Machines).await?),
        ("exec-on", [host, script @ ..]) if !script.is_empty() => {
            match call(&conn, Request::ExecOn { host: host.to_string(), script: script.join(" ") }).await? {
                Response::ExecResult { output, exit_code, .. } => {
                    print!("{}", String::from_utf8_lossy(&output));
                    eprintln!("exit code {exit_code:?}");
                }
                other => println!("{other:?}"),
            }
        }
        ("exec", script) if !script.is_empty() => match call(&conn, Request::Exec { script: script.join(" ") }).await? {
            Response::ExecResult { output, exit_code, truncated } => {
                print!("{}", String::from_utf8_lossy(&output));
                eprintln!("exit code {exit_code:?}{}", if truncated { " (output truncated)" } else { "" });
            }
            other => println!("{other:?}"),
        },
        ("upload", [file, remote]) => {
            let data = std::fs::read(file).with_context(|| format!("read {file}"))?;
            let (mut send, mut recv) = conn.open_bi().await?;
            write_frame(&mut send, &Request::Upload { path: remote.to_string(), len: data.len() as u64 }).await?;
            send.write_all(&data).await?;
            send.finish()?;
            println!("{:?}", read_frame::<Response>(&mut recv).await?.context("no response")?);
        }
        ("attach", [session]) => attach(&conn, session).await?,
        ("bench", [session] | [session, _]) => bench(&conn, session, rounds).await?,
        _ => bail!("{USAGE}"),
    }
    conn.close(0u32.into(), b"bye");
    endpoint.close().await;
    Ok(())
}

/// `id` at 127.0.0.1, on the UDP port of the etd that runs with these files.
fn local_addr(paths: &Paths, id: EndpointId) -> anyhow::Result<EndpointAddr> {
    let status = config::running_status(paths)?.context("--local: no etd runs with these files")?;
    if status.addr.id != id {
        bail!("--local: the etd that runs here is {}, not {id}", status.addr.id);
    }
    // A LAN address has the port that etd bound; a public one may have the router's.
    let ours = |a: &&std::net::SocketAddr| matches!(a.ip(), std::net::IpAddr::V4(ip) if ip.is_private() || ip.is_loopback());
    let port = status.addr.ip_addrs().find(ours).context("--local: the etd that runs here has no LAN IPv4 address yet")?.port();
    Ok(EndpointAddr::new(id).with_ip_addr(std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port))))
}

/// The selected path: "direct <addr>" or "relay <url>", with its RTT.
fn path(conn: &Connection) -> String {
    let paths = conn.paths();
    let Some(p) = paths.iter().find(|p| p.is_selected()) else {
        return "none yet".into();
    };
    let kind = if p.is_relay() { "relay" } else { "direct" };
    format!("{kind} {:?} rtt {:?}", p.remote_addr(), p.rtt())
}

async fn call(conn: &Connection, request: Request) -> anyhow::Result<Response> {
    let (mut send, mut recv) = conn.open_bi().await?;
    write_frame(&mut send, &request).await?;
    send.finish()?;
    read_frame(&mut recv).await?.context("no response")
}

async fn open_control(conn: &Connection, session: &str) -> anyhow::Result<(SendStream, RecvStream)> {
    let (mut send, mut recv) = conn.open_bi().await?;
    write_frame(&mut send, &Request::Control { target: Target::Attach(session.into()) }).await?;
    match read_frame::<Response>(&mut recv).await?.context("no response")? {
        Response::ControlStarted => Ok((send, recv)),
        other => bail!("control refused: {other:?}"),
    }
}

async fn attach(conn: &Connection, session: &str) -> anyhow::Result<()> {
    let (mut send, mut recv) = open_control(conn, session).await?;
    let up = tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if send.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                break;
            }
        }
        let _ = send.finish();
    });
    let mut stdout = tokio::io::stdout();
    while let Some(frame) = read_frame::<ControlFrame>(&mut recv).await? {
        match frame {
            ControlFrame::Stdout(bytes) => {
                stdout.write_all(&bytes).await?;
                stdout.flush().await?;
            }
            ControlFrame::Stderr(line) => eprintln!("tmux stderr: {line}"),
            ControlFrame::Exit(code) => {
                eprintln!("tmux exited: {code:?}");
                break;
            }
        }
    }
    up.abort();
    Ok(())
}

/// Splits tmux -C output into lines across frame borders.
struct Lines {
    buf: Vec<u8>,
}

impl Lines {
    async fn next(&mut self, recv: &mut RecvStream) -> anyhow::Result<String> {
        loop {
            if let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let line = String::from_utf8_lossy(&self.buf[..i]).into_owned();
                self.buf.drain(..=i);
                return Ok(line);
            }
            match read_frame::<ControlFrame>(recv).await?.context("stream ended")? {
                ControlFrame::Stdout(bytes) => self.buf.extend_from_slice(&bytes),
                ControlFrame::Stderr(line) => eprintln!("tmux stderr: {line}"),
                ControlFrame::Exit(code) => bail!("tmux exited: {code:?}"),
            }
        }
    }
}

/// A reply block end: `%end <time> <number> <flags>` (or `%error`).
fn reply_end(line: &str) -> Option<bool> {
    let mut f = line.split(' ');
    let tag = f.next()?;
    if tag != "%end" && tag != "%error" {
        return None;
    }
    Some(f.nth(2) == Some("1"))
}

async fn bench(conn: &Connection, session: &str, n: NonZeroU32) -> anyhow::Result<()> {
    let (mut send, mut recv) = open_control(conn, session).await?;
    let mut lines = Lines { buf: Vec::new() };
    // tmux answers the attach itself first (flags 0).
    while reply_end(&lines.next(&mut recv).await?) != Some(false) {}
    let mut times = Vec::new();
    for _ in 0..n.get() {
        let t = Instant::now();
        send.write_all(b"display-message -p etd-bench\n").await?;
        while reply_end(&lines.next(&mut recv).await?) != Some(true) {}
        times.push(t.elapsed());
    }
    send.finish()?;
    times.sort();
    let mean = times.iter().sum::<Duration>() / n.get();
    println!(
        "{n} round trips: min {:?}, median {:?}, mean {mean:?}, max {:?}; path now: {}",
        times[0],
        times[times.len() / 2],
        times[times.len() - 1],
        path(conn)
    );
    Ok(())
}
