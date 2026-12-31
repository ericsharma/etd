//! One request on one stream: who may make it, and who answers it.
use et_proto::network::Kind;
use et_proto::{read_frame, write_frame, HostInfo, Request, Response, TmuxStatus};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::EndpointId;
use tracing::{debug, info, warn};

use super::admission::kind_word;
use super::pipe::{control, pipe};
use super::transfer::{deliver, log_send, offer, share};
use super::{member_name, State};
use crate::{config, events, files, inbox, local, logbook, mm, network, ops, pair, tmux};

/// The longest a single `Foreground` holds pushes back.
const FOREGROUND_MAX: u64 = 120;

pub(super) async fn serve_stream(
    state: &std::sync::Arc<State>,
    conn: &Connection,
    peer: EndpointId,
    (kind, managed): (Kind, bool),
    mut send: SendStream,
    mut recv: RecvStream,
) -> anyhow::Result<()> {
    let request = match read_frame::<Request>(&mut recv).await {
        Ok(Some(request)) => request,
        Ok(None) => return Ok(()),
        // Most often a request from a newer app or etd: say so.
        Err(e) => {
            let why = format!("etd {} here does not know this request ({e:#}); update etd on this machine", env!("CARGO_PKG_VERSION"));
            let _ = write_frame(&mut send, &Response::Error(why)).await;
            let _ = send.finish();
            return Ok(());
        }
    };
    // A revoke between the connection's start and this stream: `kind` was
    // read at the start. Read the network again so a revoked member (or a
    // machine made a device, or a member made managed) gets nothing, not
    // even a stream already open.
    let me = state.endpoint().id();
    let (now, reaches) = match network::load(&state.paths) {
        Ok(Some(signed)) => (signed.network.member(&peer).map(|m| (m.kind, m.managed)), signed.network.may_reach(&peer, &me)),
        Ok(None) => (None, false),
        Err(e) => {
            warn!("{e:#}");
            let _ = write_frame(&mut send, &Response::Error("this machine cannot read its network document".into())).await;
            let _ = send.finish();
            return Ok(());
        }
    };
    if now != Some((kind, managed)) {
        info!("{} is no longer a {} of the network: closing", peer.fmt_short(), kind_word(kind));
        conn.close(2u32.into(), b"revoked");
        return Ok(());
    }
    // A managed member reaches only managed machines (plans/003, D3). It
    // still pulls the document at its start, and may ping.
    if !reaches && !matches!(request, Request::Ping | Request::Network) {
        info!("refused a request from managed member {}", peer.fmt_short());
        let why = "this machine does not take requests from a managed member".to_string();
        write_frame(&mut send, &Response::Error(why)).await?;
        send.finish()?;
        return Ok(());
    }
    debug!("request: {}", request_summary(&request));
    let reply = match request {
        Request::Hello { .. } => Response::HostInfo(HostInfo {
            host_name: tmux::host_name(),
            os: std::env::consts::OS.into(),
            etd_version: env!("CARGO_PKG_VERSION").into(),
            // Found again each time: tmux may have started after etd.
            tmux: tmux::find(&state.env).await,
        }),
        Request::ListSessions => match tmux::find(&state.env).await {
            TmuxStatus::Found(t) => match tmux::list_sessions(&state.env, &t).await {
                Ok(sessions) => Response::Sessions(sessions),
                Err(e) => Response::Error(format!("{e:#}")),
            },
            TmuxStatus::NotFound(why) => Response::Error(format!("tmux not found: {why}")),
        },
        Request::Control { target } => return control(state, conn, target, send, recv).await,
        Request::Connect { host, port } => return crate::forward::handle(state, peer, host, port, send, recv).await,
        Request::LocalPort { session, port, open } => crate::loopback::serve(state, (kind, peer), &session, port, open).await,
        Request::Watch { json } => crate::watch::serve(state, kind, &json).await,
        Request::LanBookmarks => Response::LanBookmarks(state.lan_bookmarks().to_vec()),
        Request::Board { json } => {
            let name = member_name(state, peer);
            let from = crate::board::Source::Peer { id: peer, name: &name, kind };
            crate::board::handle(state.endpoint(), &state.paths, state.connections(), from, &json).await
        }
        Request::Ping => Response::Pong,
        // Already paired.
        Request::Pair { .. } => Response::Paired { host_name: tmux::host_name() },
        Request::Exec { script } => ops::exec(&state.env, &script).await,
        Request::Upload { path, len } => ops::upload(&state.env, &path, len, &mut recv).await,
        Request::Agent { host: None } => match mm::wait_for_service(&state.env).await {
            Ok(()) => {
                let agent = mm::agent_local(&state.env);
                return pipe(state, conn, agent, Response::AgentStarted, "mm agent on this machine", send, recv).await;
            }
            Err(e) => Response::Error(format!("{e:#}")),
        },
        // Another machine of the network: sent on over iroh.
        request @ (Request::Agent { host: Some(_) } | Request::ExecOn { .. }) => {
            return local::forward(request, recv, send, state.endpoint(), &state.paths, &state.connections).await
        }
        Request::Join { .. } => Response::Error("already a member of this network".into()),
        Request::Network => match network::load(&state.paths) {
            Ok(Some(signed)) => {
                // A machine asks at its start. If it missed a key change, the
                // document alone is no use to it: `watch` sends it the change.
                if kind == Kind::Machine {
                    state.peers.asked(peer, managed);
                }
                Response::NetworkDoc(signed)
            }
            Ok(None) => Response::Error("no network yet".into()),
            Err(e) => Response::Error(format!("{e:#}")),
        },
        // Only machines change the network (D1).
        Request::NetworkUpdate { .. } if kind != Kind::Machine || managed => {
            Response::Error("only machines with the network key send network updates".into())
        }
        Request::NetworkUpdate { network } => match network::apply(&state.paths, &network) {
            Ok(changed) => {
                if changed {
                    info!("network updated by {}", peer.fmt_short());
                }
                Response::Pong
            }
            Err(e) => Response::Error(format!("{e:#}")),
        },
        Request::NetworkRotate { .. } | Request::NetworkMoved { .. } if kind != Kind::Machine || managed => {
            Response::Error("only machines with the network key change the network key".into())
        }
        Request::NetworkMoved { chain } => match network::apply_moved(&state.paths, me, &chain) {
            Ok(changed) => {
                if changed {
                    info!("network key changed by {} (managed: no key here)", peer.fmt_short());
                }
                Response::Pong
            }
            Err(e) => {
                warn!("network key change from {} refused: {e:#}", peer.fmt_short());
                Response::Error(format!("{e:#}"))
            }
        },
        Request::NetworkRotate { chain, key } => match network::apply_rotation(&state.paths, state.endpoint().id(), &chain, &key) {
            Ok(changed) => {
                if changed {
                    info!("network key changed by {}", peer.fmt_short());
                }
                Response::Pong
            }
            Err(e) => {
                warn!("network key change from {} refused: {e:#}", peer.fmt_short());
                Response::Error(format!("{e:#}"))
            }
        },
        Request::Notify { .. } if kind != Kind::Machine => Response::Error("only machines send notes".into()),
        Request::Notify { note } => {
            debug!("note from {}: {} {}/{}", peer.fmt_short(), note.kind, note.machine, note.session);
            events::deliver(state, &note).await;
            Response::Pong
        }
        Request::NotifyAsk { .. } if kind != Kind::Machine => Response::Error("only machines send notes".into()),
        Request::NotifyAsk { note, ask } => {
            debug!("question from {}: {}/{}", peer.fmt_short(), note.machine, note.session);
            events::deliver_ask(state, &note, &ask).await;
            Response::Pong
        }
        Request::NotifyFile { .. } if kind != Kind::Machine => Response::Error("only machines send notes".into()),
        Request::NotifyFile { to, item } => {
            debug!("a file for {} on {}", to.fmt_short(), item.machine);
            events::deliver_file(state, to, &item).await;
            Response::Pong
        }
        // The words of the owner: an agent's machine must not send them.
        Request::Answer { .. } if kind != Kind::Device => Response::Error("only the owner's devices answer an agent".into()),
        Request::Answer { session, ask_id, text } => {
            crate::answer::answer(state, &member_name(state, peer), &session, &ask_id, &text).await
        }
        Request::Foreground { until } => {
            let until = until.min(config::now_secs() + FOREGROUND_MAX);
            state.foreground.lock().unwrap().insert(peer, until);
            Response::Pong
        }
        // Only a machine with the network key can let the new member in.
        Request::Invite { .. } if !holds_key(state) => {
            Response::Error("this machine holds no network key, so it cannot invite: ask one of the owner's machines".into())
        }
        Request::Invite { kind } => match pair::invite_url(&state.paths, &state.public_addr(state.endpoint()), &tmux::host_name(), kind) {
            Ok(url) => Response::Invitation { url },
            Err(e) => Response::Error(format!("{e:#}")),
        },
        Request::Machines => match mm::machines(&state.env).await {
            Ok(list) => Response::Machines(list),
            Err(e) => Response::Error(format!("{e:#}")),
        },
        Request::Deliver { hash, session } => return deliver(state, conn, peer, hash, session, send).await,
        Request::Send { .. } => Response::Error("Send is for the local socket (`etd send`)".into()),
        Request::Forward { .. } => Response::Error("Forward is for the local socket (`etd forward`)".into()),
        Request::JoinNetwork { .. } => Response::Error("JoinNetwork is for the local socket (`etd join`)".into()),
        Request::Shared => {
            let (paths, me) = (state.paths.clone(), member_name(state, state.endpoint().id()));
            Response::SharedList(tokio::task::spawn_blocking(move || files::shared(&paths, &me)).await?)
        }
        Request::Offer { path } => return offer(state, &path, send, recv).await,
        Request::Blobs => {
            let files = state.connections.files.get(&state.paths).await?;
            let own = inbox::hashes(&files, peer, config::now_secs()).await?;
            return files.serve_stream(conn.stable_id() as u64, recv, send, own).await;
        }
        // By the connection's id: nobody asks for what waits for another.
        Request::Inbox => match inbox::list(state, peer, config::now_secs()).await {
            Ok(list) => Response::InboxList(list),
            Err(e) => Response::Error(format!("{e:#}")),
        },
        Request::Done { hash } => match inbox::done(state, peer, hash.into()).await {
            Ok(()) => Response::Pong,
            Err(e) => Response::Error(format!("{e:#}")),
        },
        Request::Share { path, to, session } => return share(state, &path, &to, session, send).await,
        Request::Unshare { path } => match files::downloads(&state.env).and_then(|d| files::unshare(&state.paths, &d, &path)) {
            Ok(()) => {
                info!("{} deleted {path}", member_name(state, peer));
                Response::Pong
            }
            Err(e) => Response::Error(format!("{e:#}")),
        },
        Request::LogInfo => logbook::info(&state.paths, &state.logbook, &member_name(state, peer)).await,
        Request::LogAppend { .. } if kind != Kind::Machine => Response::Error("only machines send transcripts".into()),
        Request::LogAppend { session_id, meta, offset, bytes } => {
            logbook::append(&state.paths, &state.logbook, &member_name(state, peer), &session_id, meta, offset, &bytes).await
        }
        Request::LogLeaf { .. } if kind != Kind::Machine => Response::Error("only machines send transcripts".into()),
        Request::LogLeaf { session_id, leaf } => {
            logbook::leaf(&state.paths, &state.logbook, &member_name(state, peer), &session_id, leaf).await
        }
        Request::LogArchives => logbook::serve::archive_names(state).await,
        Request::LogSessions { since } => logbook::serve::sessions(state, since).await,
        Request::LogPage { list, since, after, limit } => logbook::serve::page(state, list, since, after, limit).await,
        Request::LogRead { machine, session_id, from } => {
            return logbook::serve::follow(state, &machine, &session_id, from, send, recv).await
        }
        Request::LogPause { machine, mm_session, paused } => logbook::serve::pause(state, &machine, &mm_session, paused).await,
        Request::Report { refresh } => return logbook::watcher::serve(state, refresh, send).await,
        Request::Grouping { change_json } => logbook::watcher::grouping(state, &change_json).await,
        Request::LogSend { selection, to, session } => return log_send(state, selection, &to, session, send).await,
        Request::Agents => {
            let mut info = crate::agents::info(state.env()).await;
            let pi = info.agents.iter().find(|a| a.id == "pi").and_then(|a| a.version.clone());
            info.live = Some(crate::live::info(state, kind == Kind::Device, pi.as_deref()));
            match serde_json::to_string(&info) {
                Ok(json) => Response::Agents { json },
                Err(e) => Response::Error(format!("{e:#}")),
            }
        }
        Request::LiveSnapshot { json } => crate::live::snapshot(state, kind == Kind::Device, &json),
        Request::LiveFollow { json } => return crate::live::follow(state, peer, kind == Kind::Device, &json, send, recv).await,
        // The words of the owner, as `Answer`: a machine is told `read_only`.
        Request::LiveCommand { json } => crate::live::command(state, peer, kind == Kind::Device, &json).await,
        Request::LiveStart { json } => crate::live::start(state, peer, kind == Kind::Device, &json).await,
        Request::AgentStatus { skip_usage } => match serde_json::to_string(&crate::agentstatus::status(state.env(), &skip_usage).await) {
            Ok(json) => Response::AgentStatus { json },
            Err(e) => Response::Error(format!("{e:#}")),
        },
        Request::LogOverview { since } => logbook::overview::serve(state, since).await,
        Request::LogSignals { since } => logbook::signals::serve(state, since).await,
        Request::LogSearch { query, limit, cursor } => logbook::search::serve(state, &query, limit, cursor.as_deref()).await,
        Request::LogUsage { since, task } => logbook::usage::serve(state, since, task).await,
        Request::FolderChanges { session, folder, since_start } => crate::folder::serve(state, &session, &folder, since_start).await,
        Request::AgentConfig => crate::agentcfg::info(state.env()).await,
        Request::Meta { refresh } => return crate::meta::serve(state, refresh, send).await,
        Request::MetaDecision { json } => crate::meta::decision(state, &json).await,
        Request::ConfigWrite { path, base, content } => {
            info!("{} writes {path}", member_name(state, peer));
            crate::agentcfg::write(state.env(), &state.paths, &path, &base, &content).await
        }
    };
    write_frame(&mut send, &reply).await?;
    send.finish()?;
    Ok(())
}

/// Whether the network document gives this machine the network key.
fn holds_key(state: &State) -> bool {
    let me = state.endpoint().id();
    network::load(&state.paths).ok().flatten().and_then(|s| s.network.member(&me).map(|m| m.holds_key())).unwrap_or(false)
}

/// `request` for the log. Never what a person or an agent wrote, and never a
/// secret: only names, sizes and kinds. Every variant is listed, so a new one
/// has to be decided here.
fn request_summary(request: &Request) -> String {
    match request {
        Request::Upload { path, len } => format!("Upload {path} ({len} bytes)"),
        Request::LogAppend { session_id, offset, bytes, .. } => format!("LogAppend {session_id} at {offset} ({} bytes)", bytes.len()),
        Request::Pair { device_name, .. } => format!("Pair from {device_name}"),
        Request::Join { name, kind, .. } => format!("Join from {name} ({})", kind_word(*kind)),
        // The link has the invite's secret.
        Request::JoinNetwork { name, .. } => format!("JoinNetwork as {name}"),
        Request::NetworkUpdate { network } => format!("NetworkUpdate ({} records)", network.network.records.len()),
        Request::NetworkRotate { chain, .. } => format!("NetworkRotate ({} key change(s))", chain.len()),
        Request::NetworkMoved { chain } => format!("NetworkMoved ({} key change(s))", chain.len()),
        Request::ConfigWrite { path, content, .. } => format!("ConfigWrite {path} ({} bytes)", content.len()),
        // Scripts often hold tokens.
        Request::Exec { script } => format!("Exec ({} bytes)", script.len()),
        Request::ExecOn { host, script } => format!("ExecOn {host} ({} bytes)", script.len()),
        Request::Notify { note } => format!("Notify {} from {}/{}", note.kind, note.machine, note.session),
        Request::NotifyAsk { note, .. } => format!("NotifyAsk {} from {}/{}", note.kind, note.machine, note.session),
        Request::Answer { session, ask_id, text } => format!("Answer to {ask_id} in {session} ({} bytes)", text.len()),
        Request::Board { json } => format!("Board ({} bytes)", json.len()),
        Request::Grouping { change_json } => format!("Grouping ({} bytes)", change_json.len()),
        Request::LiveSnapshot { json } => format!("LiveSnapshot ({} bytes)", json.len()),
        Request::LiveFollow { json } => format!("LiveFollow ({} bytes)", json.len()),
        Request::LiveCommand { json } => format!("LiveCommand ({} bytes)", json.len()),
        Request::LiveStart { json } => format!("LiveStart ({} bytes)", json.len()),
        Request::MetaDecision { json } => format!("MetaDecision ({} bytes)", json.len()),
        Request::LogSearch { query, .. } => format!("LogSearch ({} bytes)", query.len()),
        // The hash is all it takes to ask for the files.
        Request::Deliver { session, .. } => format!("Deliver (session {session:?})"),
        Request::Done { .. } => "Done".into(),
        Request::NotifyFile { to, item } => format!("NotifyFile for {} from {} ({} bytes)", to.fmt_short(), item.machine, item.size),
        Request::Hello { .. }
        | Request::ListSessions
        | Request::Control { .. }
        | Request::Ping
        | Request::Agent { .. }
        | Request::Machines
        | Request::Network
        | Request::Invite { .. }
        | Request::Foreground { .. }
        | Request::Send { .. }
        | Request::Shared
        | Request::Offer { .. }
        | Request::Blobs
        | Request::Share { .. }
        | Request::Unshare { .. }
        | Request::Inbox
        | Request::LogInfo
        | Request::LogArchives
        | Request::LogSessions { .. }
        | Request::LogPage { .. }
        | Request::LogRead { .. }
        | Request::LogPause { .. }
        | Request::LogLeaf { .. }
        | Request::Report { .. }
        | Request::LogSend { .. }
        | Request::Agents
        | Request::AgentStatus { .. }
        | Request::LogOverview { .. }
        | Request::LogSignals { .. }
        | Request::AgentConfig
        | Request::Meta { .. }
        | Request::Connect { .. }
        | Request::LanBookmarks
        | Request::Forward { .. }
        | Request::FolderChanges { .. }
        | Request::LogUsage { .. }
        | Request::LocalPort { .. }
        | Request::Watch { .. } => {
            format!("{request:?}")
        }
    }
}

#[cfg(test)]
mod tests {
    use et_proto::{logbook, Note};

    use super::*;

    #[test]
    fn a_request_in_the_log_shows_no_text_and_no_secret() {
        const S: &str = "SENTINEL";
        let note = Note { kind: "notify".into(), machine: "m".into(), session: "s".into(), title: S.into(), body: S.into() };
        let ask: logbook::Ask = logbook::Ask { id: "a".into(), text: S.into(), yes: false };
        let key = [0xAB; 32];
        let item = et_proto::InboxItem { hash: key, machine: "m".into(), name: S.into(), size: 1, is_dir: false, sent: 0 };
        let requests = [
            Request::Answer { session: "s".into(), ask_id: "a".into(), text: S.into() },
            Request::Board { json: S.into() },
            Request::Notify { note: note.clone() },
            Request::NotifyAsk { note, ask },
            Request::Grouping { change_json: S.into() },
            Request::MetaDecision { json: S.into() },
            Request::LogSearch { query: S.into(), limit: 0, cursor: Some(S.into()) },
            Request::LiveSnapshot { json: S.into() },
            Request::LiveFollow { json: S.into() },
            Request::LiveCommand { json: S.into() },
            Request::LiveStart { json: S.into() },
            Request::Exec { script: S.into() },
            Request::ExecOn { host: "m".into(), script: S.into() },
            Request::ConfigWrite { path: "p".into(), base: String::new(), content: S.into() },
            Request::NetworkRotate { chain: vec![], key },
            Request::Pair { secret: key, device_name: "d".into() },
            Request::Join { secret: key, name: "n".into(), kind: Kind::Device },
            Request::JoinNetwork { url: S.into(), name: "n".into() },
            Request::Deliver { hash: key, session: None },
            Request::Done { hash: key },
            Request::NotifyFile { to: iroh::SecretKey::from_bytes(&key).public(), item },
        ];
        for request in requests {
            let text = request_summary(&request);
            // 0xAB is 171 in `Debug`.
            assert!(!text.contains(S) && !text.contains("171") && !text.is_empty(), "{text}");
        }
        assert_eq!(request_summary(&Request::Ping), "Ping");
    }
}
