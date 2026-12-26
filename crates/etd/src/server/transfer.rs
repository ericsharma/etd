//! Files between the members: deliver, offer, share, and a part of a transcript.
use std::time::Duration;

use anyhow::Context;
use et_proto::{write_frame, Response};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::EndpointId;
use tracing::{info, warn};

use super::{member_name, State};
use crate::{files, local, logbook, mm};

/// `Offer`s at one time: each holds its files in the store, and one task,
/// for up to `OFFER_TIMEOUT`.
pub(super) const OFFERS: usize = 32;
const OFFER_TIMEOUT: Duration = Duration::from_secs(3600);

/// Fetches a collection from the member at the other end of `conn` into
/// `~/etd-downloads/` (files.rs): `Progress` frames, then `Delivered`.
pub(super) async fn deliver(
    state: &State,
    conn: &Connection,
    peer: EndpointId,
    hash: [u8; 32],
    session: Option<String>,
    mut send: SendStream,
) -> anyhow::Result<()> {
    let hash = iroh_blobs::Hash::from_bytes(hash);
    let moves = crate::moves::dir(&state.paths);
    let delivered = async {
        let files = state.connections.files.get(&state.paths).await?;
        let downloads = files::downloads(&state.env)?;
        files::deliver(&files, conn, hash, &downloads, &moves, &mut send).await
    }
    .await;
    let reply = match delivered {
        Ok(tops) => {
            let paths: Vec<String> = tops.iter().map(|p| p.display().to_string()).collect();
            let from = member_name(state, peer);
            info!("files from {from}: {}", paths.join(", "));
            // A session that moves here is not one of the user's files.
            if !tops.iter().all(|t| t.starts_with(&moves)) {
                if let Err(e) = files::log_delivery(&state.paths, &tops, &from, session.as_deref()) {
                    warn!("delivery log: {e:#}");
                }
            }
            let mut typed = false;
            if let Some(session) = session {
                match mm::type_into(&state.env, &session, &mm::typed_paths(&paths)).await {
                    Ok(()) => typed = true,
                    Err(e) => warn!("paths not typed into {session}: {e:#}"),
                }
            }
            Response::Delivered { paths, typed }
        }
        Err(e) => {
            warn!("files from {}: {e:#}", peer.fmt_short());
            Response::Error(format!("{e:#}"))
        }
    };
    write_frame(&mut send, &reply).await?;
    send.finish()?;
    Ok(())
}

/// `Offer`: offers a shared file or folder for `Blobs` until the asker
/// closes this stream.
pub(super) async fn offer(state: &State, path: &str, mut send: SendStream, mut recv: RecvStream) -> anyhow::Result<()> {
    let permit = state.offers.try_acquire();
    let offered = async {
        if permit.is_err() {
            anyhow::bail!("{OFFERS} files are offered already; try again when one is copied");
        }
        let full = files::inside(&files::downloads(&state.env)?, path)?;
        let files = state.connections.files.get(&state.paths).await?;
        files.import(&[full]).await
    }
    .await;
    let outgoing = match offered {
        Ok(outgoing) => outgoing,
        Err(e) => {
            write_frame(&mut send, &Response::Error(format!("{e:#}"))).await?;
            send.finish()?;
            return Ok(());
        }
    };
    write_frame(&mut send, &Response::Offered { hash: *outgoing.hash().as_bytes(), total: outgoing.total }).await?;
    // Held until the asker finishes or drops the stream.
    let _ = tokio::time::timeout(OFFER_TIMEOUT, recv.read_to_end(1024)).await;
    drop(outgoing);
    let _ = send.finish();
    Ok(())
}

/// `Share`: type a shared path into a session here, or send it to another
/// machine (typed into `session` there).
pub(super) async fn share(state: &State, path: &str, to: &str, session: Option<String>, mut send: SendStream) -> anyhow::Result<()> {
    let me = member_name(state, state.endpoint().id());
    let shared = async {
        let full = files::inside(&files::downloads(&state.env)?, path)?;
        if to == me {
            let session = session.context("say which session to type into")?;
            let paths = vec![full.display().to_string()];
            mm::type_into(&state.env, &session, &mm::typed_paths(&paths)).await?;
            return Ok(Response::Delivered { paths, typed: true });
        }
        local::send_files(state.endpoint(), &state.paths, &state.connections, &[full], to, session, &mut send).await
    }
    .await;
    let reply = shared.unwrap_or_else(|e| Response::Error(format!("{e:#}")));
    write_frame(&mut send, &reply).await?;
    send.finish()?;
    Ok(())
}

/// `LogSend`: a part of a transcript as a Markdown file on the machine `to`,
/// typed into `session` there (empty: not typed). As `Share`.
pub(super) async fn log_send(
    state: &State,
    selection: et_proto::logbook::LogSelection,
    to: &str,
    session: String,
    mut send: SendStream,
) -> anyhow::Result<()> {
    let me = member_name(state, state.endpoint().id());
    let session = Some(session).filter(|s| !s.is_empty());
    let sent = async {
        let (name, doc) = logbook::serve::markdown(state, &selection).await?;
        if to == me {
            let dir = files::downloads(&state.env)?;
            let path = files::place(&dir, &name, doc.as_bytes())?;
            let paths = vec![path.display().to_string()];
            let typed = match session {
                Some(session) => {
                    mm::type_into(&state.env, &session, &mm::typed_paths(&paths)).await?;
                    true
                }
                None => false,
            };
            return Ok(Response::Delivered { paths, typed });
        }
        // Sent from a temporary copy: the target keeps the file.
        let staged = files::Staged::new(&state.paths, &name, doc.as_bytes())?;
        let sent = std::slice::from_ref(&staged.path);
        local::send_files(state.endpoint(), &state.paths, &state.connections, sent, to, session, &mut send).await
    }
    .await;
    let reply = sent.unwrap_or_else(|e| Response::Error(format!("{e:#}")));
    write_frame(&mut send, &reply).await?;
    send.finish()?;
    Ok(())
}
