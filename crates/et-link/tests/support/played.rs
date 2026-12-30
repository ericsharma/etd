//! Test support: a machine that the test plays itself, on offline endpoints on
//! localhost, so it says what it wants when it wants to. No `mm`, no etd.
#![allow(dead_code)]
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use et_link::{ControlStream, ControlTarget, Link, LogKey, LogStream, MmAttachment, RemoteHost};
use et_proto::{read_frame, write_frame, ControlFrame, Request, Response, ALPN};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::{presets, Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, SecretKey};
use manymux::proto::{self as mp, tag, FrameReader};

/// The answer must come now, not at a timeout of the connection (30 s).
pub async fn soon<T>(what: &str, f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), f).await.unwrap_or_else(|_| panic!("too slow: {what}"))
}

/// The app's connection to a machine, and that machine's side of it.
pub struct Pair {
    pub host: Arc<RemoteHost>,
    pub conn: Connection,
    pub link: Arc<Link>,
    /// The machine's endpoint, and the only address book that the app has.
    pub machine: Endpoint,
}

impl Pair {
    pub async fn new() -> Self {
        Self::with_keys(SecretKey::generate(), SecretKey::generate()).await
    }

    /// With ids that are the same each time.
    pub async fn with_keys(machine: SecretKey, app: SecretKey) -> Self {
        let machine = Endpoint::builder(presets::Minimal).secret_key(machine).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
        let port = machine.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
        let book = MemoryLookup::new();
        book.add_endpoint_info(EndpointAddr::new(machine.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port))));
        let link = Link::from_endpoint(Endpoint::builder(presets::Minimal).secret_key(app).address_lookup(book).bind().await.unwrap());
        let accept = async { machine.accept().await.unwrap().await.unwrap() };
        let (host, conn) = soon("connect", async { tokio::join!(link.connect(machine.id().to_string(), None), accept) }).await;
        Self { host: host.unwrap(), conn, link, machine }
    }

    /// The next stream the app opens, and its request.
    pub async fn stream(&self) -> (Request, SendStream, RecvStream) {
        soon("a stream", async {
            let (send, mut recv) = self.conn.accept_bi().await.unwrap();
            let request = read_frame::<Request>(&mut recv).await.unwrap().unwrap();
            (request, send, recv)
        })
        .await
    }

    /// Makes the app's call `call`, and gives it `answers`: what the machine
    /// was asked, and what the app got.
    pub async fn asked<T>(&self, call: impl Future<Output = T>, answers: &[Response]) -> (Request, T) {
        let machine = async {
            let (request, mut send, recv) = self.stream().await;
            for answer in answers {
                write_frame(&mut send, answer).await.unwrap();
            }
            send.finish().unwrap();
            (request, recv)
        };
        let (got, (request, _recv)) = tokio::join!(soon("the answer", call), machine);
        (request, got)
    }

    /// Takes an `Agent` stream and answers its first manymux request.
    pub async fn agent(&self, answer: mp::Response) -> Node {
        let (request, mut send, recv) = self.stream().await;
        assert!(matches!(request, Request::Agent { .. }), "{request:?}");
        write_frame(&mut send, &Response::AgentStarted).await.unwrap();
        let mut node = Node { send, up: FrameReader::new(recv) };
        assert_eq!(node.next().await.tag, tag::REQUEST);
        node.down(tag::RESPONSE, &mp::encode(&answer).unwrap()).await;
        node
    }

    pub async fn attach(&self) -> (Arc<MmAttachment>, Node) {
        let size = mp::Size::new(80, 24);
        let answer = mp::Response::Attached { size, paste: true, scroll: true, rename: true, events: true, read_only: true, reuse: true };
        let attach = self.host.mm_attach(None, "t".into(), 80, 24, 0, false);
        let (attachment, node) = tokio::join!(attach, self.agent(answer));
        (attachment.unwrap(), node)
    }

    pub async fn control(&self) -> (Arc<ControlStream>, SendStream, RecvStream) {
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

    pub async fn follow(&self) -> (Arc<LogStream>, SendStream, RecvStream) {
        let key = LogKey { machine: "trigkey".into(), session_id: "s".into() };
        let (stream, (request, send, recv)) = tokio::join!(self.host.logbook_follow(key, 0), self.stream());
        assert!(matches!(request, Request::LogRead { .. }), "{request:?}");
        (stream.unwrap(), send, recv)
    }

    pub fn revoke(&self) {
        self.conn.close(2u32.into(), b"revoked");
    }
}

/// `mm agent` at the end of a stream.
pub struct Node {
    pub send: SendStream,
    pub up: FrameReader<RecvStream>,
}

impl Node {
    pub async fn down(&mut self, tag: u8, body: &[u8]) {
        let mut bytes = Vec::new();
        mp::write_frame(&mut bytes, tag, body).await.unwrap();
        write_frame(&mut self.send, &ControlFrame::Stdout(bytes)).await.unwrap();
    }

    pub async fn next(&mut self) -> mp::Frame {
        soon("a frame from the app", self.up.next()).await.unwrap().expect("the app's side is open")
    }
}
