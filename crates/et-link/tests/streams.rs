//! How streams end (Board #259, #260): attachments, the event feed, followed
//! transcripts, `tmux -C` and single answers, against a machine this test
//! plays itself, so it can revoke, stall, or send junk at the moment it wants
//! to. No `mm`, no etd.
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use et_link::{
    ControlStream, ControlTarget, Link, LinkError, LogKey, LogSelection, LogStream, MmAttachment, MmOutput, RemoteHost, ReportProgress,
    SendProgress,
};
use et_proto::{read_frame, write_frame, ControlFrame, Request, Response, ALPN};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::{presets, Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr};
use manymux::proto::{self as mp, tag, FrameReader};

/// The answer must come now, not at a timeout of the connection (30 s).
async fn soon<T>(what: &str, f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), f).await.unwrap_or_else(|_| panic!("too slow: {what}"))
}

/// The app's connection to a machine, and that machine's side of it.
struct Pair {
    host: Arc<RemoteHost>,
    conn: Connection,
    _ends: (Arc<Link>, Endpoint),
}

impl Pair {
    async fn new() -> Self {
        let machine = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
        let port = machine.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
        let book = MemoryLookup::new();
        book.add_endpoint_info(EndpointAddr::new(machine.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port))));
        let link = Link::from_endpoint(Endpoint::builder(presets::Minimal).address_lookup(book).bind().await.unwrap());
        let accept = async { machine.accept().await.unwrap().await.unwrap() };
        let (host, conn) = soon("connect", async { tokio::join!(link.connect(machine.id().to_string(), None), accept) }).await;
        Self { host: host.unwrap(), conn, _ends: (link, machine) }
    }

    /// The next stream the app opens, and its request.
    async fn stream(&self) -> (Request, SendStream, RecvStream) {
        soon("a stream", async {
            let (send, mut recv) = self.conn.accept_bi().await.unwrap();
            let request = read_frame::<Request>(&mut recv).await.unwrap().unwrap();
            (request, send, recv)
        })
        .await
    }

    /// Takes an `Agent` stream and answers its first manymux request.
    async fn agent(&self, answer: mp::Response) -> Node {
        let (request, mut send, recv) = self.stream().await;
        assert!(matches!(request, Request::Agent { .. }), "{request:?}");
        write_frame(&mut send, &Response::AgentStarted).await.unwrap();
        let mut node = Node { send, up: FrameReader::new(recv) };
        assert_eq!(node.next().await.tag, tag::REQUEST);
        node.down(tag::RESPONSE, &mp::encode(&answer).unwrap()).await;
        node
    }

    async fn attach(&self) -> (Arc<MmAttachment>, Node) {
        let size = mp::Size::new(80, 24);
        let answer = mp::Response::Attached { size, paste: true, scroll: true, rename: true, events: true, read_only: true, reuse: true };
        let attach = self.host.mm_attach(None, "t".into(), 80, 24, 0, false);
        let (attachment, node) = tokio::join!(attach, self.agent(answer));
        (attachment.unwrap(), node)
    }

    async fn control(&self) -> (Arc<ControlStream>, SendStream, RecvStream) {
        let target = ControlTarget::Attach { name: "t".into() };
        let machine = async {
            let (request, mut send, recv) = self.stream().await;
            assert!(matches!(request, Request::Control { .. }), "{request:?}");
            write_frame(&mut send, &Response::ControlStarted).await.unwrap();
            (send, recv)
        };
        let (control, (send, recv)) = tokio::join!(self.host.open_control(target), machine);
        (control.unwrap(), send, recv)
    }

    async fn follow(&self) -> (Arc<LogStream>, SendStream, RecvStream) {
        let key = LogKey { machine: "trigkey".into(), session_id: "s".into() };
        let (stream, (request, send, recv)) = tokio::join!(self.host.logbook_follow(key, 0), self.stream());
        assert!(matches!(request, Request::LogRead { .. }), "{request:?}");
        (stream.unwrap(), send, recv)
    }

    fn revoke(&self) {
        self.conn.close(2u32.into(), b"revoked");
    }
}

/// `mm agent` at the end of a stream.
struct Node {
    send: SendStream,
    up: FrameReader<RecvStream>,
}

impl Node {
    async fn down(&mut self, tag: u8, body: &[u8]) {
        let mut bytes = Vec::new();
        mp::write_frame(&mut bytes, tag, body).await.unwrap();
        write_frame(&mut self.send, &ControlFrame::Stdout(bytes)).await.unwrap();
    }

    async fn next(&mut self) -> mp::Frame {
        soon("a frame from the app", self.up.next()).await.unwrap().expect("the app's side is open")
    }
}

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
        let what = LogSelection::Finding { run_id: "r".into(), finding_id: "f".into() };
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
