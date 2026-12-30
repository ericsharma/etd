//! How streams end (Board #259, #260): attachments, the event feed, followed
//! transcripts, `tmux -C` and single answers, against a machine this test
//! plays itself, so it can revoke, stall, or send junk at the moment it wants
//! to. No `mm`, no etd.
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use et_link::{ControlTarget, LinkError, LogSelection, MmAttachment, MmOutput, RemoteHost, ReportProgress, SendProgress};
use et_proto::{write_frame, ControlFrame, Response};
use manymux::proto::{self as mp, tag};

#[path = "support/played.rs"]
mod played;
use played::{soon, Pair};

async fn next(attachment: &MmAttachment) -> Result<MmOutput, LinkError> {
    soon("the next output", attachment.next()).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revoke_says_not_paired() {
    let pair = Pair::new().await;
    let (attachment, mut node) = pair.attach().await;
    let (events, _feed) = tokio::join!(pair.host.mm_events(), pair.agent(mp::Response::Ok));
    let events = events.unwrap();
    node.down(tag::DATA, b"hi").await;
    assert_eq!(next(&attachment).await.unwrap(), MmOutput::Data { bytes: b"hi".to_vec() });

    pair.revoke();
    for _ in 0..2 {
        let end = next(&attachment).await;
        assert!(matches!(end, Err(LinkError::NotPaired { .. })), "{end:?}");
    }
    let end = soon("the end of the feed", events.next()).await;
    assert!(matches!(end, Err(LinkError::NotPaired { .. })), "{end:?}");
    let typed = attachment.write(b"x".to_vec()).await;
    assert!(matches!(typed, Err(LinkError::NotPaired { .. })), "{typed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_an_agent_says_why() {
    let pair = Pair::new().await;
    // A frame no etd sends: over the limit.
    let (attachment, mut node) = pair.attach().await;
    node.send.write_all(&u32::MAX.to_be_bytes()).await.unwrap();
    let end = next(&attachment).await;
    assert!(matches!(&end, Err(LinkError::Protocol { message }) if message.contains("frame too large")), "{end:?}");

    // The agent failed without a word on stderr.
    let (attachment, mut node) = pair.attach().await;
    write_frame(&mut node.send, &ControlFrame::Exit(Some(3))).await.unwrap();
    let end = next(&attachment).await;
    assert!(matches!(&end, Err(LinkError::Remote { message }) if message.contains('3')), "{end:?}");

    // With one: its words.
    let (attachment, mut node) = pair.attach().await;
    write_frame(&mut node.send, &ControlFrame::Stderr("no such node".into())).await.unwrap();
    write_frame(&mut node.send, &ControlFrame::Exit(Some(1))).await.unwrap();
    let end = next(&attachment).await;
    assert!(matches!(&end, Err(LinkError::Remote { message }) if message.contains("no such node")), "{end:?}");

    // It ended well (the node went away): the app attaches again.
    let (attachment, mut node) = pair.attach().await;
    write_frame(&mut node.send, &ControlFrame::Exit(Some(0))).await.unwrap();
    let end = next(&attachment).await;
    assert!(matches!(end, Err(LinkError::Closed { .. })), "{end:?}");
}

/// The chunks of two pastes never mix: the node joins what comes before a
/// `PASTE_END` into one file.
#[tokio::test(flavor = "multi_thread")]
async fn pastes_at_once_stay_whole() {
    const LEN: usize = 5 * mp::PASTE_CHUNK + 7;
    let pair = Pair::new().await;
    let (attachment, mut node) = pair.attach().await;
    let app = async {
        let (a, b, typed) = tokio::join!(
            attachment.paste("png".into(), vec![b'a'; LEN]),
            attachment.paste("JPEG".into(), vec![b'b'; LEN]),
            attachment.write(b"typed".to_vec()),
        );
        a.unwrap();
        b.unwrap();
        typed.unwrap();
    };
    let machine = async {
        let (mut files, mut file, mut typed) = (Vec::new(), Vec::new(), Vec::new());
        while files.len() < 2 || typed.is_empty() {
            let frame = node.next().await;
            match frame.tag {
                tag::PASTE => file.extend(frame.body),
                tag::PASTE_END => {
                    let info: mp::PasteInfo = mp::decode(&frame.body).unwrap();
                    files.push((info.kind, std::mem::take(&mut file)));
                }
                tag::DATA => typed.extend(frame.body),
                other => panic!("{other:#x}"),
            }
        }
        (files, typed)
    };
    let ((), (mut files, typed)) = tokio::join!(app, machine);
    files.sort();
    assert_eq!(typed, b"typed");
    let sums: Vec<_> = files.iter().map(|(kind, f)| (kind.as_str(), f.len(), f[0], f.iter().all(|b| *b == f[0]))).collect();
    assert_eq!(sums, [("jpg", LEN, b'b', true), ("png", LEN, b'a', true)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_images_are_pasted() {
    let pair = Pair::new().await;
    let (attachment, _node) = pair.attach().await;
    for kind in ["", "heic", "png/../x", "../../.ssh/authorized_keys"] {
        let pasted = soon("a refusal", attachment.paste(kind.into(), vec![1])).await;
        assert!(matches!(pasted, Err(LinkError::Invalid { .. })), "{kind:?}: {pasted:?}");
    }
    let empty = soon("a refusal", attachment.paste("png".into(), Vec::new())).await;
    assert!(matches!(empty, Err(LinkError::Invalid { .. })), "{empty:?}");
}

/// A large paste on a slow uplink: output still comes, the ping is answered
/// before the rest of the paste, and leaving does not wait for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_paste_blocks_nothing_else() {
    let pair = Pair::new().await;
    let (attachment, mut node) = pair.attach().await;
    let paste = |a: &Arc<MmAttachment>| {
        let a = a.clone();
        tokio::spawn(async move { a.paste("png".into(), vec![1; 12 << 20]).await })
    };
    // The node reads nothing for now: the stream's window fills up.
    let pasting = paste(&attachment);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!pasting.is_finished());
    node.down(tag::PING, &[]).await;
    node.down(tag::DATA, b"live").await;
    assert_eq!(next(&attachment).await.unwrap(), MmOutput::Data { bytes: b"live".to_vec() });
    let mut tags = Vec::new();
    while tags.last() != Some(&tag::PASTE_END) {
        tags.push(node.next().await.tag);
    }
    let pong = tags.iter().position(|t| *t == tag::PONG).expect("an answer to the ping");
    assert!(pong < tags.len() / 2, "the ping waited for the paste: frame {pong} of {}", tags.len());
    soon("the paste", pasting).await.unwrap().unwrap();

    let pasting = paste(&attachment);
    tokio::time::sleep(Duration::from_millis(300)).await;
    soon("detach", attachment.detach()).await;
    let pasted = soon("the end of the paste", pasting).await.unwrap();
    assert!(matches!(pasted, Err(LinkError::Closed { .. })), "{pasted:?}");
    let typed = soon("a refusal", attachment.write(b"x".to_vec())).await;
    assert!(matches!(typed, Err(LinkError::Closed { .. })), "{typed:?}");
}

/// Keystrokes sent before `detach` arrive before it.
#[tokio::test(flavor = "multi_thread")]
async fn detach_comes_after_the_keystrokes() {
    let pair = Pair::new().await;
    let (attachment, mut node) = pair.attach().await;
    tokio::join!(async { attachment.write(b"last words".to_vec()).await.unwrap() }, attachment.detach());
    assert_eq!(node.next().await.body, b"last words");
    assert_eq!(node.next().await.tag, tag::DETACH);
    assert!(soon("the end", node.up.next()).await.unwrap().is_none());
}

/// An attachment the app lets go of (no `detach`) ends both ways at once:
/// no task reads on until the machine says something.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_attachment_ends_its_stream() {
    let pair = Pair::new().await;
    let (attachment, mut node) = pair.attach().await;
    drop(attachment);
    assert!(soon("the end of the app's side", node.up.next()).await.unwrap().is_none());
    soon("the app to stop reading", node.send.stopped()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_a_followed_transcript_ends_the_wait() {
    let pair = Pair::new().await;
    let (stream, mut send, mut recv) = pair.follow().await;
    write_frame(&mut send, &Response::LogChunk { offset: 3, bytes: b"{}\n".to_vec(), live: true }).await.unwrap();
    assert_eq!(soon("a chunk", stream.next()).await.unwrap().lines, ["{}"]);

    let waiting = tokio::spawn({
        let stream = stream.clone();
        async move { stream.next().await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished());
    stream.close();
    let end = soon("the waiting next", waiting).await.unwrap();
    assert!(matches!(end, Err(LinkError::Closed { .. })), "{end:?}");
    let end = soon("a next after close", stream.next()).await;
    assert!(matches!(end, Err(LinkError::Closed { .. })), "{end:?}");
    // The machine hears both: the app asks for nothing, and reads nothing.
    assert_eq!(soon("the app's side to end", recv.read(&mut [0; 8])).await.unwrap(), None);
    soon("the app to stop reading", send.stopped()).await.unwrap();
}

/// The end of a stream came before the revoke, and the app reads it after:
/// the revoke is still the answer. Without one, the stream just ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_revoke_after_the_end_of_a_stream_says_not_paired() {
    for revoked in [false, true] {
        let pair = Pair::new().await;
        let (control, mut control_down, _control_up) = pair.control().await;
        let (log, mut log_down, _log_up) = pair.follow().await;
        for down in [&mut control_down, &mut log_down] {
            down.finish().unwrap();
            // The app's side has the end.
            assert_eq!(soon("the end to arrive", down.stopped()).await.unwrap(), None);
        }
        if revoked {
            pair.revoke();
            soon("the revoke to arrive", pair.host.closed()).await;
        }
        let ends = [soon("control", control.next()).await.map(|_| ()), soon("log", log.next()).await.map(|_| ())];
        for end in ends {
            match end {
                Err(LinkError::NotPaired { .. }) if revoked => {}
                Err(LinkError::Closed { .. }) if !revoked => {}
                other => panic!("revoked {revoked}: {other:?}"),
            }
        }
    }
}

struct Quiet;

impl SendProgress for Quiet {
    fn on_progress(&self, _: u64, _: u64) {}
}

impl ReportProgress for Quiet {
    fn on_progress(&self, _: String, _: u32, _: u32) {}
}

type Asked = Pin<Box<dyn Future<Output = Result<(), LinkError>> + Send>>;

type Ask = fn(Arc<RemoteHost>) -> Asked;

/// Every request with one answer.
const ASKS: [(&str, Ask); 9] = [
    ("ping", |h| Box::pin(async move { h.ping().await.map(|_| ()) })),
    ("upload", |h| Box::pin(async move { h.upload("~/x".into(), vec![0; 100]).await.map(|_| ()) })),
    ("open_control", |h| Box::pin(async move { h.open_control(ControlTarget::Attach { name: "t".into() }).await.map(|_| ()) })),
    ("connect_lan", |h| Box::pin(async move { h.connect_lan("nas".into(), 80).await.map(|_| ()) })),
    ("fetch_file", |h| Box::pin(async move { h.fetch_file("x".into(), "/nowhere".into(), Arc::new(Quiet)).await.map(|_| ()) })),
    ("share_file", |h| Box::pin(async move { h.share_file("x".into(), "m".into(), None, Arc::new(Quiet)).await.map(|_| ()) })),
    ("report", |h| Box::pin(async move { h.report(false, Arc::new(Quiet)).await.map(|_| ()) })),
    ("meta", |h| Box::pin(async move { h.meta(false, Arc::new(Quiet)).await.map(|_| ()) })),
    ("logbook_send", |h| {
        let what = LogSelection::Finding { run_id: "r".into(), finding_id: "f".into(), proposal_id: None };
        Box::pin(async move { h.logbook_send(what, "m".into(), String::new(), Arc::new(Quiet)).await.map(|_| ()) })
    }),
];

#[tokio::test(flavor = "multi_thread")]
async fn a_request_without_its_answer_says_why() {
    for (name, ask) in ASKS {
        // The machine gives up this one stream.
        let pair = Pair::new().await;
        let (end, _) = tokio::join!(soon(name, ask(pair.host.clone())), async {
            let (_, mut down, up) = pair.stream().await;
            down.reset(0u32.into()).unwrap();
            up
        });
        assert!(matches!(end, Err(LinkError::Closed { .. })), "{name}, reset: {end:?}");
        // An etd that drops what it does not know.
        let (end, _) = tokio::join!(soon(name, ask(pair.host.clone())), async {
            let (_, mut down, up) = pair.stream().await;
            down.finish().unwrap();
            up
        });
        assert!(matches!(end, Err(LinkError::Protocol { .. })), "{name}, no answer: {end:?}");
        // A revoke.
        let (end, _) = tokio::join!(soon(name, ask(pair.host.clone())), async {
            let stream = pair.stream().await;
            pair.revoke();
            stream
        });
        assert!(matches!(end, Err(LinkError::NotPaired { .. })), "{name}, revoked: {end:?}");
    }
}

/// A stream that breaks while the connection lives is `Closed` (connect
/// again), not a mismatch of versions.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_stream_is_closed() {
    let pair = Pair::new().await;
    let (control, mut down, mut up) = pair.control().await;
    // Cut off inside a frame.
    down.write_all(&[0, 0, 0, 9, 1]).await.unwrap();
    down.finish().unwrap();
    let end = soon("the cut-off frame", control.next()).await;
    assert!(matches!(end, Err(LinkError::Closed { .. })), "{end:?}");
    // tmux went away: nobody reads what is typed.
    up.stop(0u32.into()).unwrap();
    let end = soon("a refused write", async {
        loop {
            if let Err(e) = control.write(b"list-windows\n".to_vec()).await {
                break e;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(matches!(end, LinkError::Closed { .. }), "{end:?}");
}

/// etd answers an upload it does not take before it has read it all.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_upload_says_why() {
    let pair = Pair::new().await;
    let (end, ()) = tokio::join!(soon("the refusal", pair.host.upload("/etc/x".into(), vec![0; 8 << 20])), async {
        let (_, mut down, up) = pair.stream().await;
        drop(up);
        // The app hears first that nobody reads.
        tokio::time::sleep(Duration::from_millis(200)).await;
        write_frame(&mut down, &Response::Error("outside home".into())).await.unwrap();
        down.finish().unwrap();
        let _ = down.stopped().await;
    });
    assert!(matches!(&end, Err(LinkError::Remote { message }) if message == "outside home"), "{end:?}");
}

/// `abort` ends a stream at once: a call that waits on it returns, and so
/// does each one after; the machine sees it reset both ways (tmux's stdin
/// closes, so it detaches). The same for a LAN connection.
#[tokio::test(flavor = "multi_thread")]
async fn an_abort_ends_the_stream_at_once() {
    let pair = Pair::new().await;
    let aborted = |end: Result<(), LinkError>| matches!(&end, Err(LinkError::Closed { message }) if message == "aborted");

    let (control, down, mut up) = pair.control().await;
    let waiting = tokio::spawn({
        let control = control.clone();
        async move { control.next().await.map(|_| ()) }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    soon("the abort", control.abort()).await;
    let end = soon("the waiting next", waiting).await.unwrap();
    assert!(aborted(end.clone()), "{end:?}");
    for end in [control.next().await.map(|_| ()), control.write(b"list-windows\n".to_vec()).await] {
        assert!(aborted(end.clone()), "{end:?}");
    }
    assert!(soon("the reset", up.read_to_end(1024)).await.is_err(), "not a clean end");
    assert!(soon("the stop", down.stopped()).await.unwrap().is_some());

    let machine = async {
        let (_, mut send, recv) = pair.stream().await;
        write_frame(&mut send, &Response::Connected).await.unwrap();
        (send, recv)
    };
    let (lan, (down, mut up)) = soon("the LAN", async { tokio::join!(pair.host.connect_lan("nas".into(), 80), machine) }).await;
    let lan = lan.unwrap();
    let waiting = tokio::spawn({
        let lan = lan.clone();
        async move { lan.read().await.map(|_| ()) }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    soon("the abort", lan.abort()).await;
    let end = soon("the waiting read", waiting).await.unwrap();
    assert!(aborted(end.clone()), "{end:?}");
    for end in [lan.read().await.map(|_| ()), lan.write(b"GET /".to_vec()).await] {
        assert!(aborted(end.clone()), "{end:?}");
    }
    assert!(soon("the reset", up.read_to_end(1024)).await.is_err(), "not a clean end");
    assert!(soon("the stop", down.stopped()).await.unwrap().is_some());

    // The connection itself stays.
    let (_, pong) = pair.asked(pair.host.ping(), &[Response::Pong]).await;
    pong.unwrap();
}

/// More than etd takes is refused here, before a byte is sent: from memory,
/// or a file.
#[tokio::test(flavor = "multi_thread")]
async fn too_large_an_upload_is_not_sent() {
    let pair = Pair::new().await;
    let too_large = et_proto::MAX_UPLOAD + 1;
    let end = pair.host.upload("~/x".into(), vec![0; too_large as usize]).await;
    assert!(matches!(end, Err(LinkError::Invalid { .. })), "{end:?}");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("clip.mov");
    std::fs::File::create(&file).unwrap().set_len(too_large).unwrap();
    let end = pair.host.upload_file(file.display().to_string(), "~/x".into(), Arc::new(Quiet)).await;
    assert!(matches!(end, Err(LinkError::Invalid { .. })), "{end:?}");
    // No stream for either: the next one is the next call's.
    let (asked, _) = pair.asked(pair.host.ping(), &[Response::Pong]).await;
    assert_eq!(asked, et_proto::Request::Ping);
}
