//! A program here with its input and output on a stream: `tmux -C`, `mm agent`.
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use et_proto::{write_frame, ControlFrame, Response, Target, TmuxStatus};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use n0_future::task::AbortOnDropHandle;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{info, warn};

use super::State;
use crate::group::{Group, GRACE};
use crate::{ops, tmux};

const READ_CHUNK: usize = 64 * 1024;

/// The longest line of a program's stderr in one frame.
const STDERR_LINE: usize = 16 * 1024;
/// A program whose peer is gone gets this long to end by itself.
const PIPE_END: Duration = Duration::from_secs(5);

/// `tmux -C` without a PTY (et-ios SPEC.md §2.1 step 4). When the phone closes
/// its side, tmux's stdin closes and tmux detaches; the session keeps running.
pub(super) async fn control(
    state: &State,
    conn: &Connection,
    target: Target,
    mut send: SendStream,
    recv: RecvStream,
) -> anyhow::Result<()> {
    let tmux = match tmux::find(&state.env).await {
        TmuxStatus::Found(t) => t,
        TmuxStatus::NotFound(why) => {
            write_frame(&mut send, &Response::Error(format!("tmux not found: {why}"))).await?;
            send.finish()?;
            return Ok(());
        }
    };
    let mut cmd = tmux::command(&state.env, &tmux);
    match &target {
        Target::Attach(name) => cmd.args(["-C", "attach-session", "-t", &format!("={name}")]),
        Target::AttachOrCreate(name) => cmd.args(["-C", "new-session", "-A", "-s", name]),
    };
    // TERM=et-ios marks E.T.'s control clients (#{client_termname}).
    cmd.env("TERM", "et-ios");
    pipe(state, conn, cmd, Response::ControlStarted, &format!("tmux -C {target:?}"), send, recv).await
}

/// Runs `cmd` with its stdin fed from the phone, and its stdout and stderr
/// sent down as `ControlFrame`s, then `Exit`. When the phone closes its side,
/// stdin closes: tmux detaches, `mm agent` ends; the sessions keep running.
/// When its connection is gone, a program that does not end then is stopped
/// with all it started. The tmux server and the manymux node that it can start
/// are not: each has a session, so a process group, of its own.
pub(super) async fn pipe(
    state: &State,
    conn: &Connection,
    mut cmd: Command,
    started: Response,
    label: &str,
    mut send: SendStream,
    mut recv: RecvStream,
) -> anyhow::Result<()> {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Ok(home) = ops::home(&state.env) {
        cmd.current_dir(home);
    }
    let mut group = match Group::spawn(&mut cmd) {
        Ok(group) => group,
        Err(e) => {
            write_frame(&mut send, &Response::Error(format!("start {label}: {e}"))).await?;
            send.finish()?;
            return Ok(());
        }
    };
    write_frame(&mut send, &started).await?;
    info!("{label} started");

    let child = group.child();
    let mut stdin = child.stdin.take().context("stdin")?;
    let mut stdout = child.stdout.take().context("stdout")?;
    let stderr = child.stderr.take().context("stderr")?;
    let (frames, mut frames_rx) = mpsc::channel::<ControlFrame>(64);

    // Phone → process. Ends when the phone finishes or drops the stream.
    let up = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut buf = vec![0u8; READ_CHUNK];
        while let Ok(Some(n)) = recv.read(&mut buf).await {
            if stdin.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
        // Dropping stdin sends EOF: tmux detaches, mm agent ends.
    }));
    let out_frames = frames.clone();
    let out = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut buf = vec![0u8; READ_CHUNK];
        while let Ok(n) = stdout.read(&mut buf).await {
            if n == 0 || out_frames.send(ControlFrame::Stdout(buf[..n].to_vec())).await.is_err() {
                break;
            }
        }
    }));
    let err_frames = frames.clone();
    let err = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut stderr = BufReader::new(stderr);
        while let Ok(Some(line)) = next_line(&mut stderr, STDERR_LINE).await {
            if err_frames.send(ControlFrame::Stderr(line)).await.is_err() {
                break;
            }
        }
    }));
    drop(frames);
    let writer = AbortOnDropHandle::new(tokio::spawn(async move {
        while let Some(frame) = frames_rx.recv().await {
            if write_frame(&mut send, &frame).await.is_err() {
                return None;
            }
        }
        Some(send)
    }));

    let ended = async {
        let _ = out.await;
        let _ = err.await;
        group.wait().await
    };
    let status = tokio::select! {
        status = ended => status?,
        _ = conn.closed() => {
            drop(up);
            match tokio::time::timeout(PIPE_END, group.wait()).await {
                Ok(status) => info!("{label}: its peer is gone; it exited: {}", status?),
                Err(_) => {
                    warn!("{label}: its peer is gone, and it runs on: stopped");
                    group.stop(GRACE).await;
                }
            }
            return Ok(());
        }
    };
    drop(up);
    info!("{label} exited: {status}");
    if let Ok(Some(mut send)) = writer.await {
        write_frame(&mut send, &ControlFrame::Exit(status.code())).await?;
        send.finish()?;
    }
    Ok(())
}

/// The next line of `r`, without its end. A longer one than `most` bytes
/// comes in parts, and bytes that are not UTF-8 as `\u{fffd}`.
async fn next_line<R: AsyncBufRead + Unpin>(r: &mut R, most: usize) -> std::io::Result<Option<String>> {
    let mut line = Vec::new();
    if r.take(most as u64).read_until(b'\n', &mut line).await? == 0 {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
        line.pop_if(|end| *end == b'\r');
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_line_without_an_end_comes_in_parts() {
        let text = [b"one\r\n\ntwo\xff\n".as_slice(), &[b'x'; 10], b"\nend"].concat();
        let mut from = BufReader::new(text.as_slice());
        let mut lines = vec![];
        while let Some(line) = next_line(&mut from, 8).await.unwrap() {
            lines.push(line);
        }
        assert_eq!(lines, ["one", "", "two\u{fffd}", "xxxxxxxx", "xx", "end"]);
    }
}
