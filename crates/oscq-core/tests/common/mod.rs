//! Synthetic OSCQuery server and OSC receiver used by the integration tests.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use oscq_core::{Command, Event, service};
use rosc::{OscMessage, OscPacket, OscType};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::broadcast;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use url::Url;

/// Path to a file under the workspace `tests/fixtures` directory.
pub fn fixture(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(rel)
}

pub fn read_fixture(rel: &str) -> Vec<u8> {
    std::fs::read(fixture(rel)).unwrap_or_else(|e| panic!("fixture {rel}: {e}"))
}

#[derive(Clone)]
pub enum Reply {
    /// Status and body, served as `application/json`.
    Body(u16, Vec<u8>),
    /// 204, no body.
    NoContent,
    /// Accept the request and never answer.
    Hang,
    /// The reply, after a delay: a read that stays in flight that long.
    After(Duration, Box<Reply>),
    /// The body in this many pieces, with this pause before each one after the first: a server
    /// that never falls silent for long, and takes long over the whole.
    Paced(usize, Duration, Vec<u8>),
}

/// The target [`WsControl::most_in_flight`] takes for the requests of every target together.
pub const EVERY_TARGET: &str = "*";

impl Reply {
    pub fn json(body: impl Into<Vec<u8>>) -> Self {
        Reply::Body(200, body.into())
    }
}

/// A minimal HTTP/1.1 server answering GET requests from a fixed route table keyed by request
/// target, for example `/`, `/?HOST_INFO`, `/foo?VALUE`. Unknown targets answer 404. When its
/// WebSocket is accepting, an upgrade request on any target opens a session driven by
/// [`WsControl`]; otherwise the upgrade is answered like a plain GET.
///
/// The `PEERS` and `CLIENT_NAME` extension (PRD 7.6) follows [`PeersMode`]: `/?PEERS`, on the
/// root only, answers the sessions open at that moment, unless the route table holds a reply
/// for that target, which then wins. The declaration itself is the `HOST_INFO` route's, see
/// [`host_info_json`]: a server that declares and one that answers are two things, so that a
/// test can have either without the other.
pub struct SyntheticServer {
    pub addr: SocketAddr,
    pub ws: Arc<WsControl>,
    task: tokio::task::JoinHandle<()>,
}

/// Something for every open WebSocket session to do.
#[derive(Debug, Clone)]
pub enum Push {
    /// A text frame, as is.
    Text(String),
    /// Text frames, as they are and in this order, in one push: a burst larger than the push
    /// queue, which would drop what overflows it.
    Texts(Vec<String>),
    /// An OSC message, sent only by the sessions listening to its path, as a real server does.
    Osc(String, Vec<OscType>),
    /// A binary frame, as is, to every session.
    Raw(Vec<u8>),
    /// Drop the TCP connection without a close frame.
    Drop,
}

/// What a [`SyntheticServer`] does with `/?PEERS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PeersMode {
    /// Not implemented: the target is unknown and answers 404, like any other. With a
    /// `HOST_INFO` that declares nothing, this is the server that knows nothing of the extension.
    #[default]
    Off,
    /// Answers its open WebSocket sessions as `CLIENTS`, with the entries added by the test,
    /// and `SENDERS` as the test set them.
    Serve,
    /// Answers 500. With a `HOST_INFO` that declares the extension, this is the server that
    /// declares and then fails.
    Fail,
}

/// One open WebSocket session, as `/?PEERS` describes it.
#[derive(Debug, Clone)]
struct Session {
    addr: SocketAddr,
    name: Option<String>,
    listens: Vec<String>,
    /// Binary frames, OSC packets, received from the client.
    packets: u64,
}

/// The WebSocket side of a [`SyntheticServer`], shared with the test.
pub struct WsControl {
    accept: AtomicBool,
    push: broadcast::Sender<Push>,
    /// Text frames received from clients, in order.
    received: Mutex<Vec<String>>,
    /// Paths listened to on the most recent session.
    listens: Mutex<HashSet<String>>,
    /// Sessions opened so far.
    sessions: AtomicUsize,
    /// The last value pushed for each path, which `?VALUE` answers.
    values: Mutex<HashMap<String, Vec<OscType>>>,
    /// Replies set while the server runs, which win over its route table.
    replaced: Mutex<HashMap<String, Reply>>,
    /// Targets of the plain GET requests received, in order.
    requests: Mutex<Vec<String>>,
    /// Per target, the requests being answered now, and the most there have been at once.
    in_flight: Mutex<HashMap<String, (usize, usize)>>,
    peers: Mutex<PeersMode>,
    /// The sessions open now, by the order they opened in.
    open: Mutex<BTreeMap<usize, Session>>,
    /// `CLIENTS` entries standing for clients other than the sessions open now.
    extra_clients: Mutex<Vec<serde_json::Value>>,
    /// `SENDERS` entries.
    senders: Mutex<Vec<serde_json::Value>>,
}

impl WsControl {
    fn new(accept: bool) -> Self {
        Self {
            accept: AtomicBool::new(accept),
            push: broadcast::channel(1024).0,
            received: Mutex::new(Vec::new()),
            listens: Mutex::new(HashSet::new()),
            sessions: AtomicUsize::new(0),
            values: Mutex::new(HashMap::new()),
            replaced: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
            in_flight: Mutex::new(HashMap::new()),
            peers: Mutex::new(PeersMode::Off),
            open: Mutex::new(BTreeMap::new()),
            extra_clients: Mutex::new(Vec::new()),
            senders: Mutex::new(Vec::new()),
        }
    }

    /// What `target` answers from now on: a server started again on the same port, seen from a
    /// client, is one whose answers changed while its socket was down.
    pub fn set_reply(&self, target: &str, reply: Reply) {
        self.replaced
            .lock()
            .unwrap()
            .insert(target.to_owned(), reply);
    }

    /// What `/?PEERS` does from now on.
    pub fn set_peers(&self, mode: PeersMode) {
        *self.peers.lock().unwrap() = mode;
    }

    /// The `CLIENTS` entries answered besides the open sessions, and the `SENDERS` entries.
    pub fn set_other_peers(
        &self,
        clients: Vec<serde_json::Value>,
        senders: Vec<serde_json::Value>,
    ) {
        *self.extra_clients.lock().unwrap() = clients;
        *self.senders.lock().unwrap() = senders;
    }

    /// Targets of the plain GET requests received so far, in order.
    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    /// How many plain GET requests of `target` have been received so far.
    pub fn requests_of(&self, target: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| *r == target)
            .count()
    }

    /// The most requests of `target` this server has been answering at once.
    pub fn most_in_flight(&self, target: &str) -> usize {
        self.in_flight
            .lock()
            .unwrap()
            .get(target)
            .map_or(0, |(_, most)| *most)
    }

    fn flight(&self, target: &str, start: bool) {
        let mut all = self.in_flight.lock().unwrap();
        let (now, most) = all.entry(target.to_owned()).or_default();
        if start {
            *now += 1;
            *most = (*most).max(*now);
        } else {
            *now = now.saturating_sub(1);
        }
    }

    /// The reply to `/?PEERS` as it stands: one `CLIENTS` entry per open session, with only the
    /// fields this server can fill, then the entries the test added.
    pub fn peers_json(&self) -> serde_json::Value {
        let mut clients: Vec<serde_json::Value> = self
            .open
            .lock()
            .unwrap()
            .values()
            .map(|s| {
                let mut c = serde_json::json!({
                    "IP": s.addr.ip().to_string(),
                    "PORT": s.addr.port(),
                    "LISTEN": s.listens,
                    "PACKETS": s.packets,
                });
                if let Some(name) = &s.name {
                    c["NAME"] = serde_json::json!(name);
                }
                c
            })
            .collect();
        clients.extend(self.extra_clients.lock().unwrap().iter().cloned());
        serde_json::json!({ "CLIENTS": clients, "SENDERS": *self.senders.lock().unwrap() })
    }

    /// Whether upgrade requests are accepted from now on.
    pub fn set_accept(&self, accept: bool) {
        self.accept.store(accept, Ordering::SeqCst);
    }

    pub fn push(&self, p: Push) {
        if let Push::Osc(path, args) = &p {
            self.values
                .lock()
                .unwrap()
                .insert(path.clone(), args.clone());
        }
        let _ = self.push.send(p);
    }

    pub fn received(&self) -> Vec<String> {
        self.received.lock().unwrap().clone()
    }

    pub fn listens(&self) -> HashSet<String> {
        self.listens.lock().unwrap().clone()
    }

    pub fn sessions(&self) -> usize {
        self.sessions.load(Ordering::SeqCst)
    }

    /// Waits until `pred` holds, or panics after five seconds.
    pub async fn wait(&self, what: &str, pred: impl Fn(&Self) -> bool) {
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while !pred(self) {
            assert!(
                std::time::Instant::now() < end,
                "timed out waiting for {what}: received {:?}, listens {:?}",
                self.received(),
                self.listens()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

impl SyntheticServer {
    /// HTTP only: an upgrade request gets the route's plain answer.
    pub async fn start(bind: &str, routes: Vec<(&str, Reply)>) -> std::io::Result<Self> {
        Self::start_with(bind, routes, false).await
    }

    /// HTTP and a WebSocket on the same port, accepting from the start.
    pub async fn start_ws(bind: &str, routes: Vec<(&str, Reply)>) -> std::io::Result<Self> {
        Self::start_with(bind, routes, true).await
    }

    /// [`SyntheticServer::start_ws`] on a socket already bound and not yet listening: the port
    /// was held, connections to it refused, and it is never free between the two.
    pub async fn start_ws_on(
        socket: tokio::net::TcpSocket,
        routes: Vec<(&str, Reply)>,
    ) -> std::io::Result<Self> {
        Self::serve_on(socket.listen(1024)?, routes, true)
    }

    async fn start_with(
        bind: &str,
        routes: Vec<(&str, Reply)>,
        accept_ws: bool,
    ) -> std::io::Result<Self> {
        Self::serve_on(TcpListener::bind(bind).await?, routes, accept_ws)
    }

    fn serve_on(
        listener: TcpListener,
        routes: Vec<(&str, Reply)>,
        accept_ws: bool,
    ) -> std::io::Result<Self> {
        let addr = listener.local_addr()?;
        let routes: Arc<HashMap<String, Reply>> =
            Arc::new(routes.into_iter().map(|(k, v)| (k.to_owned(), v)).collect());
        let ws = Arc::new(WsControl::new(accept_ws));
        let control = Arc::clone(&ws);
        let task = tokio::spawn(async move {
            while let Ok((stream, peer)) = listener.accept().await {
                let routes = Arc::clone(&routes);
                let control = Arc::clone(&control);
                tokio::spawn(async move {
                    let _ = serve(stream, peer, &routes, &control).await;
                });
            }
        });
        Ok(Self { addr, ws, task })
    }

    pub fn base_url(&self) -> Url {
        Url::parse(&format!("http://{}", self.addr)).unwrap()
    }
}

impl Drop for SyntheticServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    mut stream: TcpStream,
    peer: SocketAddr,
    routes: &HashMap<String, Reply>,
    ws: &WsControl,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut chunk).await?;
        if n == 0 || buf.len() > 16 * 1024 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&buf);
    let header = |name: &str| {
        head.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_owned())
        })
    };
    let upgrade = header("upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if upgrade && ws.accept.load(Ordering::SeqCst) {
        let key = header("sec-websocket-key").unwrap_or_default();
        let pushes = ws.push.subscribe();
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            derive_accept_key(key.as_bytes())
        );
        stream.write_all(response.as_bytes()).await?;
        let socket = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
        let session = ws.sessions.fetch_add(1, Ordering::SeqCst);
        ws.open.lock().unwrap().insert(
            session,
            Session {
                addr: peer,
                name: None,
                listens: Vec::new(),
                packets: 0,
            },
        );
        ws_session(socket, session, ws, pushes).await;
        ws.open.lock().unwrap().remove(&session);
        return Ok(());
    }
    let target = head
        .lines()
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .unwrap_or("")
        .to_owned();
    ws.requests.lock().unwrap().push(target.clone());
    let flight = Flight::start(ws, &target);
    answer(&mut stream, &target, routes, ws, flight).await
}

/// A request being answered. It ends just before the last bytes of its answer are written, not
/// after: a client that has them may send its next request before this task runs again, and the
/// two would count as being answered at once.
struct Flight<'a> {
    ws: &'a WsControl,
    target: &'a str,
}

impl<'a> Flight<'a> {
    fn start(ws: &'a WsControl, target: &'a str) -> Self {
        ws.flight(target, true);
        ws.flight(EVERY_TARGET, true);
        Self { ws, target }
    }
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        self.ws.flight(EVERY_TARGET, false);
        self.ws.flight(self.target, false);
    }
}

/// The answer to a plain GET of `target`.
async fn answer(
    stream: &mut TcpStream,
    target: &str,
    routes: &HashMap<String, Reply>,
    ws: &WsControl,
    flight: Flight<'_>,
) -> std::io::Result<()> {
    // A value pushed over the WebSocket is the server's current value: `?VALUE` answers it.
    let pushed = target
        .strip_suffix("?VALUE")
        .and_then(|p| ws.values.lock().unwrap().get(p).cloned())
        .map(|args| {
            let body = serde_json::json!({ "VALUE": oscq_core::ws::args_to_json(&args) });
            Reply::json(body.to_string())
        });
    // `?PEERS` on the root only; a reply the test put in the route table wins.
    let peers = || match (target, *ws.peers.lock().unwrap()) {
        ("/?PEERS", PeersMode::Serve) => Some(Reply::json(ws.peers_json().to_string())),
        ("/?PEERS", PeersMode::Fail) => Some(Reply::Body(500, Vec::new())),
        _ => None,
    };
    let mut reply = pushed
        .or_else(|| ws.replaced.lock().unwrap().get(target).cloned())
        .or_else(|| routes.get(target).cloned())
        .or_else(peers)
        .unwrap_or(Reply::Body(404, Vec::new()));
    while let Reply::After(delay, then) = reply {
        tokio::time::sleep(delay).await;
        reply = *then;
    }
    let response = match reply {
        Reply::Hang => {
            tokio::time::sleep(Duration::from_secs(60)).await;
            return Ok(());
        }
        Reply::After(..) => unreachable!("unwrapped above"),
        Reply::Paced(pieces, pause, body) => {
            let head = format!(
                "HTTP/1.1 200 X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await?;
            let mut flight = Some(flight);
            let mut left = body.len();
            for (i, piece) in body.chunks(body.len().div_ceil(pieces).max(1)).enumerate() {
                if i > 0 {
                    tokio::time::sleep(pause).await;
                }
                left -= piece.len();
                if left == 0 {
                    drop(flight.take());
                }
                stream.write_all(piece).await?;
                stream.flush().await?;
            }
            return stream.shutdown().await;
        }
        Reply::NoContent => b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_vec(),
        Reply::Body(status, body) => {
            let mut r = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            r.extend_from_slice(&body);
            r
        }
    };
    drop(flight);
    stream.write_all(&response).await?;
    stream.shutdown().await
}

async fn ws_session(
    socket: WebSocketStream<TcpStream>,
    session: usize,
    ws: &WsControl,
    mut pushes: broadcast::Receiver<Push>,
) {
    let (mut sink, mut incoming) = socket.split();
    let mut listens = HashSet::new();
    ws.listens.lock().unwrap().clear();
    // What `/?PEERS` says of this session.
    let describe = |edit: &dyn Fn(&mut Session)| {
        if let Some(s) = ws.open.lock().unwrap().get_mut(&session) {
            edit(s);
        }
    };
    loop {
        tokio::select! {
            m = incoming.next() => match m {
                Some(Ok(Message::Text(t))) => {
                    let v: serde_json::Value =
                        serde_json::from_str(t.as_str()).unwrap_or_default();
                    let path = v["DATA"].as_str().unwrap_or_default().to_owned();
                    match v["COMMAND"].as_str() {
                        Some("LISTEN") => {
                            listens.insert(path);
                        }
                        Some("IGNORE") => {
                            listens.remove(&path);
                        }
                        Some("CLIENT_NAME") => describe(&|s| s.name = Some(path.clone())),
                        _ => {}
                    }
                    ws.received.lock().unwrap().push(t.as_str().to_owned());
                    *ws.listens.lock().unwrap() = listens.clone();
                    let mut sorted: Vec<String> = listens.iter().cloned().collect();
                    sorted.sort();
                    describe(&|s| s.listens = sorted.clone());
                }
                Some(Ok(Message::Binary(_))) => describe(&|s| s.packets += 1),
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return,
            },
            p = pushes.recv() => {
                let frame = match p {
                    Ok(Push::Text(t)) => Message::text(t),
                    Ok(Push::Texts(texts)) => {
                        for t in texts {
                            if sink.feed(Message::text(t)).await.is_err() {
                                return;
                            }
                        }
                        if sink.flush().await.is_err() {
                            return;
                        }
                        continue;
                    }
                    Ok(Push::Osc(addr, args)) => {
                        if !listens.contains(&addr) {
                            continue;
                        }
                        let packet = OscPacket::Message(OscMessage { addr, args });
                        Message::binary(rosc::encoder::encode(&packet).unwrap())
                    }
                    Ok(Push::Raw(bytes)) => Message::binary(bytes),
                    Ok(Push::Drop) | Err(broadcast::error::RecvError::Closed) => return,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                };
                if sink.send(frame).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// A UDP socket standing for the OSC receiver behind an OSCQuery server.
pub struct OscReceiver {
    pub socket: UdpSocket,
}

impl OscReceiver {
    pub async fn bind(addr: &str) -> std::io::Result<Self> {
        Ok(Self {
            socket: UdpSocket::bind(addr).await?,
        })
    }

    pub fn port(&self) -> u16 {
        self.socket.local_addr().unwrap().port()
    }

    /// Next OSC packet, decoded, or a panic after two seconds.
    pub async fn recv(&self) -> OscPacket {
        let mut buf = vec![0u8; 65536];
        let n = tokio::time::timeout(Duration::from_secs(2), self.socket.recv(&mut buf))
            .await
            .expect("no OSC packet within 2 s")
            .unwrap();
        rosc::decoder::decode_udp(&buf[..n]).unwrap().1
    }
}

/// A TCP socket bound to a port of the system's choosing and not listening: the port is held,
/// so no other process takes it, and a connection to it is refused until
/// [`SyntheticServer::start_ws_on`] makes it listen (PITFALLS.md, a port assumed free).
pub fn held_port() -> (tokio::net::TcpSocket, u16) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}

/// Attempts at finding one port number free for both protocols before giving up.
const ONE_PORT_ATTEMPTS: usize = 32;

/// A synthetic server and an OSC receiver on one port number, as a server that leaves its OSC
/// port to be inferred from its HTTP port has them. Each bind is made, never assumed: the
/// receiver first, on a port the system chose and so could bind, then the server on that
/// number, and another number if TCP refuses this one. A number free in TCP may be refused in
/// UDP, and the reverse: Windows reserves ranges per protocol, anew at each boot (PITFALLS.md).
pub async fn server_and_receiver_on_one_port(
    routes: Vec<(&str, Reply)>,
) -> (SyntheticServer, OscReceiver) {
    server_and_receiver_on_one_port_with(routes, |_| {}).await.0
}

/// [`server_and_receiver_on_one_port`], `before_udp` called with each number before the
/// receiver is bound on it, and the number of attempts it took.
///
/// TCP is bound first, on port 0, and the number it gave is then asked of UDP. The other way
/// round cannot survive Windows: its TCP exclusions are contiguous ranges that it does not take
/// out of the UDP ephemeral pool, so UDP hands out consecutive numbers inside one and every
/// attempt is refused with `os error 10013`, a band as wide as the loop (PITFALLS.md). A number
/// the system itself gave for a TCP bind is never in an excluded range, so only the UDP side is
/// left to retry, and that is a collision rather than a reservation. The numbers that failed
/// are held until a pair is made, so the system moves on instead of offering them again, and
/// the listener is handed to the server still bound: a port released is not a port kept.
pub async fn server_and_receiver_on_one_port_with(
    routes: Vec<(&str, Reply)>,
    mut before_udp: impl FnMut(u16),
) -> ((SyntheticServer, OscReceiver), usize) {
    let mut refused = Vec::new();
    let mut held = Vec::new();
    for attempt in 1..=ONE_PORT_ATTEMPTS {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        before_udp(port);
        match OscReceiver::bind(&format!("127.0.0.1:{port}")).await {
            Ok(receiver) => {
                let server = SyntheticServer::serve_on(listener, routes.clone(), false).unwrap();
                return ((server, receiver), attempt);
            }
            Err(e) => {
                refused.push(format!("{port}: {e}"));
                held.push(listener);
            }
        }
    }
    panic!("no port free in both TCP and UDP in {ONE_PORT_ATTEMPTS} attempts: {refused:?}")
}

/// A document of `n` methods spread over containers of 100 children, as a JSON string.
pub fn large_document(n: usize) -> String {
    let groups: Vec<String> = (0..n.div_ceil(100))
        .map(|g| format!(r#""g{g}":{}"#, large_group(g, n)))
        .collect();
    format!(r#"{{"FULL_PATH":"/","CONTENTS":{{{}}}}}"#, groups.join(","))
}

/// The container `/g{g}` of [`large_document`], as its own subtree request returns it.
pub fn large_group(g: usize, n: usize) -> String {
    let children: Vec<String> = ((g * 100)..((g + 1) * 100).min(n))
        .map(|i| {
            format!(
                r#""p{i}":{{"FULL_PATH":"/g{g}/p{i}","TYPE":"f","ACCESS":3,"VALUE":[0.5],"RANGE":[{{"MIN":0,"MAX":1}}]}}"#
            )
        })
        .collect();
    format!(
        r#"{{"FULL_PATH":"/g{g}","CONTENTS":{{{}}}}}"#,
        children.join(",")
    )
}

/// A `HOST_INFO` naming the server and sending OSC to `osc_port`. With `peers`, it declares the
/// `PEERS` and `CLIENT_NAME` extension (PRD 7.6); without, it declares nothing of it, as every
/// server did before the extension existed.
pub fn host_info_json(name: &str, osc_port: u16, peers: bool) -> String {
    let mut extensions = serde_json::json!({"VALUE": true, "LISTEN": true});
    if peers {
        extensions["PEERS"] = true.into();
        extensions["CLIENT_NAME"] = true.into();
    }
    serde_json::json!({"NAME": name, "OSC_PORT": osc_port, "EXTENSIONS": extensions}).to_string()
}

/// The routes of a server publishing [`large_document`]: the root, each container, the `?VALUE`
/// of each method, and a `HOST_INFO` sending OSC to `osc_port`.
pub fn large_routes(n: usize, osc_port: u16) -> Vec<(String, Reply)> {
    let mut routes = vec![
        ("/".to_owned(), Reply::json(large_document(n))),
        (
            "/?HOST_INFO".to_owned(),
            Reply::json(format!(
                r#"{{"NAME":"synthetic {n}","OSC_PORT":{osc_port},"EXTENSIONS":{{"VALUE":true,"LISTEN":true}}}}"#
            )),
        ),
    ];
    routes.extend((0..n.div_ceil(100)).map(|g| (format!("/g{g}"), Reply::json(large_group(g, n)))));
    routes.extend((0..n).map(|i| {
        (
            format!("/g{}/p{i}?VALUE", i / 100),
            Reply::json(r#"{"VALUE":[0.5]}"#),
        )
    }));
    routes
}

/// Borrowed routes, the form [`SyntheticServer::start`] takes.
pub fn borrowed(routes: &[(String, Reply)]) -> Vec<(&str, Reply)> {
    routes
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect()
}

/// A chain of `depth` nested containers below the root, as a JSON string.
pub fn deep_document(depth: usize) -> String {
    let mut path = String::new();
    let mut open = String::from(r#"{"FULL_PATH":"/","CONTENTS":{"#);
    let mut close = String::from("}}");
    for i in 0..depth {
        path.push_str(&format!("/n{i}"));
        open.push_str(&format!(r#""n{i}":{{"FULL_PATH":"{path}","CONTENTS":{{"#));
        close.push_str("}}");
    }
    open + &close
}

/// The network service on the current runtime, with its events and a count of notify calls.
pub struct Harness {
    pub commands: flume::Sender<Command>,
    pub events: flume::Receiver<Event>,
    pub notified: Arc<AtomicUsize>,
}

pub fn harness() -> Harness {
    harness_named(None)
}

/// The network service giving `client_name` to the servers that take one.
pub fn harness_named(client_name: Option<&str>) -> Harness {
    let (tx, rx) = flume::unbounded();
    let notified = Arc::new(AtomicUsize::new(0));
    let n = Arc::clone(&notified);
    let notify: service::Notify = Arc::new(move || {
        n.fetch_add(1, Ordering::SeqCst);
    });
    let runtime = tokio::runtime::Handle::current();
    let commands = match client_name {
        Some(name) => service::spawn_named(&runtime, tx, notify, name),
        None => service::spawn(&runtime, tx, notify),
    };
    Harness {
        commands,
        events: rx,
        notified,
    }
}

/// The network service reading servers over HTTP as `http` says.
pub fn harness_reading(http: oscq_core::ClientConfig) -> Harness {
    let (tx, events) = flume::unbounded();
    let notified = Arc::new(AtomicUsize::new(0));
    let runtime = tokio::runtime::Handle::current();
    let commands = service::spawn_configured(&runtime, tx, Arc::new(|| {}), "test", http);
    Harness {
        commands,
        events,
        notified,
    }
}

impl Harness {
    pub async fn until(&self, mut pred: impl FnMut(&Event) -> bool) -> Vec<Event> {
        let mut seen = Vec::new();
        loop {
            let e = tokio::time::timeout(Duration::from_secs(5), self.events.recv_async())
                .await
                .unwrap_or_else(|_| panic!("timed out, seen: {seen:?}"))
                .unwrap();
            let done = pred(&e);
            seen.push(e);
            if done {
                return seen;
            }
        }
    }

    /// Every event that arrives within `window`.
    pub async fn quiet(&self, window: Duration) -> Vec<Event> {
        let end = tokio::time::Instant::now() + window;
        let mut seen = Vec::new();
        while let Ok(Ok(e)) = tokio::time::timeout_at(end, self.events.recv_async()).await {
            seen.push(e);
        }
        seen
    }
}
