//! The network half of the application: commands in, events out, all I/O on a `tokio` runtime.
//!
//! The UI sends [`Command`]s on a `flume` channel and drains [`Event`]s from another. After each
//! event the service calls a notify callback, which the UI uses to request a repaint. Nothing here
//! knows about the UI toolkit.

use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use rosc::OscType;
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use url::Url;

use crate::client::{AttributeReply, ClientConfig, ClientError, Document, OscQueryClient};
use crate::document::{Diagnostic, ParseReport};
use crate::host_info::{HostInfo, OscDestination, SendBlocked};
use crate::osc::{OscUdpSender, coerce_args, encode_message};
use crate::path::OscPath;
use crate::peers::PeersReading;
use crate::server::{DiscoveredServer, ServerId};
use crate::types::TypeSignature;
use crate::ws::{self, ServerCommand};

/// UI to network.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Fetch `HOST_INFO`, then the whole tree.
    Connect {
        server_id: ServerId,
        http_base: Url,
    },
    Disconnect {
        server_id: ServerId,
    },
    /// The OSC port the user sets for a server whose port is inferred, `None` to infer it again.
    /// Kept across connections of that server; an advertised port stands.
    SetOscPort {
        server_id: ServerId,
        port: Option<u16>,
    },
    /// Fetch the subtree at a full path, its values included. From the root, the server as a
    /// whole is asked again, its `HOST_INFO` too.
    RefreshTree {
        server_id: ServerId,
        from_path: String,
    },
    /// `?VALUE` on one path.
    RefreshValue {
        server_id: ServerId,
        path: String,
    },
    /// Coerce `args` to `signature`, send over UDP to the destination from `HOST_INFO`, log it,
    /// then refresh the value if `refresh_after`.
    SendOsc {
        server_id: ServerId,
        path: OscPath,
        signature: TypeSignature,
        args: Vec<OscType>,
        refresh_after: bool,
    },
    /// Messages sent at once, a preset recall: each as `SendOsc` would, each its own UDP packet,
    /// logged as one block entry named `label` holding them all.
    SendBlock {
        server_id: ServerId,
        label: String,
        messages: Vec<BlockMessage>,
    },
    /// Ask for value updates of one method over the WebSocket. Kept across reconnections.
    Listen {
        server_id: ServerId,
        path: String,
    },
    /// Stop the value updates of one method.
    Ignore {
        server_id: ServerId,
        path: String,
    },
    /// `?PEERS` on the root of one server (PRD 7.6), answered by [`Event::Peers`]. Never sent to
    /// a server whose `HOST_INFO` does not declare the extension: the answer is then the reason,
    /// with no request made. `quiet`: the answer is queued without waking the UI, which reads it
    /// on its next frame; for the readings a timer asks for, so that a poll of several servers
    /// costs the window one frame and not one per server.
    RefreshPeers {
        server_id: ServerId,
        quiet: bool,
    },
    Shutdown,
}

/// One message of a [`Command::SendBlock`].
#[derive(Debug, Clone, PartialEq)]
pub struct BlockMessage {
    pub path: OscPath,
    pub signature: TypeSignature,
    pub args: Vec<OscType>,
    pub refresh_after: bool,
}

/// What a user is shown when something fails: what was being done, the failing path, when there
/// is one, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserFacingError {
    pub operation: Operation,
    pub path: Option<String>,
    pub message: String,
}

/// The operation an error comes from. When the same operation later succeeds on the same server,
/// and on the same path for those that have one, [`Event::Succeeded`] reports it: the error no
/// longer describes the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    /// Connecting: the HTTP client, then the tree from `/`.
    Connect,
    /// Loading the subtree at the error's path.
    LoadTree,
    /// Reading the value at the error's path.
    ReadValue,
    /// Sending OSC to the error's path.
    Send,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportState {
    Connecting,
    /// Tree loaded over HTTP, no WebSocket: values on refresh only.
    HttpOnly,
    /// WebSocket accepted, but nothing received on it yet: a server may accept the socket and
    /// never notify, as Max 9 does. Values are still on refresh only as far as anyone can tell.
    WebSocketOpen,
    /// The server has sent at least one notification or value frame on this socket: values
    /// it pushes are shown as they arrive.
    WebSocketLive,
    /// The WebSocket failed or dropped; the next attempt is in `retry_in`. Values are on refresh
    /// only meanwhile.
    WebSocketLost {
        retry_in: Duration,
        reason: String,
    },
    Disconnected,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Out,
    In,
}

/// One OSC message, sent or received, for the traffic log.
#[derive(Debug, Clone, PartialEq)]
pub struct TrafficRecord {
    /// Monotonic.
    pub at: Instant,
    pub server_id: ServerId,
    pub direction: Direction,
    pub path: String,
    pub type_tags: String,
    pub args: Vec<OscType>,
    /// The messages of a block sent at once, in order; empty for a single message. A block's own
    /// `path` is its label and it has no arguments.
    pub block: Vec<TrafficRecord>,
}

/// What a query for the local network met, and what came back.
///
/// A send the system accepts is not a query the network received. On macOS, a build whose local
/// network permission has not been granted has its sends refused for the first seconds and
/// accepted after that, silently, while nothing from any real interface ever reaches it: the
/// error stops, the filtering does not (PITFALLS.md, 2026-11-18). So these states say what was
/// observed and no more, and none of them says the network is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalNetwork {
    /// The system refused to send. Nothing has been asked of the network, and `reason` is the
    /// system's own words for why.
    Refused { reason: String },
    /// The system took a query. Whether it left this machine is not known.
    Asked,
    /// Queries have been taken and nothing has answered from any interface but loopback.
    /// Either nothing is there, or this application is not allowed to hear it: the window may
    /// say which only once something has answered.
    Unanswered,
    /// Something answered from an interface that is not loopback. The queries of this machine
    /// are getting out and its answers in, so what is not found now really is not answering.
    Heard,
}

/// Network to UI.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    ServerFound(DiscoveredServer),
    ServerChanged(DiscoveredServer),
    ServerStale(DiscoveredServer),
    /// What the system did with a query for the local network, and whether anything answered.
    /// Nothing may be concluded about what is or is not on the network until something has
    /// (law 1).
    LocalNetwork(LocalNetwork),
    /// `HOST_INFO` arrived. `destination` says where OSC goes, or why nothing can be sent.
    HostInfo {
        server_id: ServerId,
        info: HostInfo,
        destination: Result<OscDestination, SendBlocked>,
        /// What the parser found unusable in that `HOST_INFO`, carried rather than left to be
        /// guessed from `info.extra`, which holds the server's unknown keys too.
        diagnostics: Vec<Diagnostic>,
    },
    /// `HOST_INFO` failed: the server is browsable but not controllable.
    HostInfoUnavailable {
        server_id: ServerId,
        reason: String,
    },
    TreeLoaded {
        server_id: ServerId,
        raw: Arc<str>,
        report: ParseReport,
    },
    SubtreeLoaded {
        server_id: ServerId,
        path: String,
        raw: Arc<str>,
        report: ParseReport,
    },
    ValueChanged {
        server_id: ServerId,
        path: String,
        value: AttributeReply,
    },
    /// The server announced a new node. That node alone is being read, its parent's other
    /// children having not changed; it arrives as a [`Event::SubtreeLoaded`] at its own path.
    PathAdded {
        server_id: ServerId,
        path: String,
    },
    /// The server announced a removed node. Listens at and below it are dropped, and nothing is
    /// read: the node leaves the local tree where it is.
    PathRemoved {
        server_id: ServerId,
        path: String,
    },
    /// The server renamed a node. Listens have moved, and nothing is read: the local tree moves
    /// the node where it is, with [`crate::Node::rename`].
    PathRenamed {
        server_id: ServerId,
        old: String,
        new: String,
    },
    TransportState {
        server_id: ServerId,
        state: TransportState,
    },
    TrafficLogged(TrafficRecord),
    /// The answer to [`Command::RefreshPeers`]: what the server published at `at`, or why it
    /// could not be read. `at` is when the answer arrived here, not when the UI took it.
    Peers {
        server_id: ServerId,
        at: Instant,
        result: Result<PeersReading, String>,
    },
    Error {
        server_id: Option<ServerId>,
        error: UserFacingError,
    },
    /// `operation` succeeded on `path`; `None` for [`Operation::Connect`], which concerns the
    /// whole server.
    Succeeded {
        server_id: ServerId,
        operation: Operation,
        path: Option<String>,
    },
}

/// Called after every event, from a runtime thread.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

struct Conn {
    client: OscQueryClient,
    /// The last `HOST_INFO` of this connection, from which the destination is derived again when
    /// the user's port changes.
    host_info: Option<HostInfo>,
    /// The diagnostics of that same `HOST_INFO`, so that reporting it again says as much as the
    /// first time.
    host_info_diagnostics: Vec<Diagnostic>,
    destination: Option<Result<OscDestination, SendBlocked>>,
    generation: u64,
    /// Methods the UI wants values for. A live WebSocket session sends `LISTEN` for each.
    listens: HashSet<String>,
    /// Wakes the WebSocket task when `listens` changes. Dropped with the connection, which stops
    /// the task.
    ws_wake: Option<flume::Sender<()>>,
    /// This end of the open WebSocket, `None` while there is none: the address the server lists
    /// this application under in `?PEERS`.
    ws_local: Option<SocketAddr>,
    /// The subtree reads in flight, one per path at most: a read asked while one of the same
    /// path is in flight joins it, and never starts beside it or in its place.
    reads: Vec<Read>,
    /// The number of the last read started on this connection.
    last_read: u64,
    /// The readings of single values under way, [`VALUE_READS`] at most.
    value_slots: Arc<Semaphore>,
    /// The paths whose value waits for a slot, each once.
    values_waiting: HashSet<String>,
    /// How many readings of a value found the server unreachable. One that has waited through
    /// such a failure is given up.
    values_unreached: u64,
}

/// Single values read at once from one server. Each reading is a connection, and so an open
/// file: macOS allows 256 to an application opened from the Finder, and a preset recall reads
/// back thousands of values.
const VALUE_READS: usize = 8;

/// The place of a value's reading in the queue of its connection.
struct ValueTurn {
    client: OscQueryClient,
    generation: u64,
    slots: Arc<Semaphore>,
    unreached: u64,
}

/// A subtree read in flight on a connection.
struct Read {
    id: u64,
    /// The path read. A rename of it, or of a path above it, carries it along: the node being
    /// read is followed, not its former name.
    path: String,
    /// Asked again while in flight: once its answer is in, the path is read once more.
    again: bool,
    /// When a structure command last touched this path while it was being read. The answer may
    /// predate or follow each such command, and replaying them cannot tell which, since a
    /// cascade of renames hands each name on to another node: the answer is dropped, and the
    /// path read again once no command has touched it for [`STRUCTURE_QUIET`].
    crossed: Option<Instant>,
    /// The server removed the node read, or one above it, and has put nothing at its path
    /// since: once quiet, it is not read again, there being nothing there to read.
    removed: bool,
}

/// What becomes of a read whose answer has arrived.
enum ReadEnd {
    /// The connection was closed or replaced: nothing is reported.
    Gone,
    /// The answer stands for this path: report it, and the read is over.
    Done(String),
    /// The answer stands for this path, which was asked again meanwhile: report it, read again.
    Again(String),
    /// A structure command crossed the read: drop the answer, read again once quiet.
    Crossed,
}

/// How long a crossed read waits after the last structure command that touched its path before
/// it goes out again: a burst of renames is answered by one read after it, not one per rename.
const STRUCTURE_QUIET: Duration = Duration::from_secs(1);

#[derive(Clone)]
struct Shared {
    conns: Arc<Mutex<HashMap<ServerId, Conn>>>,
    /// OSC ports set by the user, per server, outliving its connections.
    user_ports: Arc<Mutex<HashMap<ServerId, u16>>>,
    sender: Arc<tokio::sync::Mutex<OscUdpSender>>,
    events: flume::Sender<Event>,
    notify: Notify,
    /// The name sent with `CLIENT_NAME` to the servers that declare it; `None` sends none.
    client_name: Option<Arc<str>>,
    /// How every server is read over HTTP.
    http: ClientConfig,
    /// What the log knows of each server: its address, and the last `?PEERS` failure logged.
    /// A lock of its own, taken only to log, never while another is held.
    log: Arc<Mutex<HashMap<ServerId, LogEntry>>>,
}

/// A server as the log names it.
#[derive(Default)]
struct LogEntry {
    /// The HTTP address it was connected at.
    server: String,
    /// The reason of the last failed `?PEERS` logged, until a reading succeeds: a poll that
    /// fails the same way every two seconds is logged once, not every two seconds.
    peers_failure: Option<String>,
}

impl Shared {
    fn emit(&self, event: Event) {
        self.log(&event);
        if self.events.send(event).is_ok() {
            (self.notify)();
        }
    }

    /// Queues an event without waking the UI: it is read on the UI's next frame, whatever asks
    /// for that frame.
    fn emit_quiet(&self, event: Event) {
        self.log(&event);
        let _ = self.events.send(event);
    }

    /// Every failure an event carries goes to the log, whole, at `warn`, naming its server: what
    /// the window shows of it, cut to fit, is in the log as it was given. Logged here, on the
    /// network side, because the UI thread does no I/O (CLAUDE.md law 6).
    fn log(&self, event: &Event) {
        let (id, what, reason) = match event {
            Event::Error { server_id, error } => {
                let what = match &error.path {
                    Some(p) => format!("{:?} {p}", error.operation),
                    None => format!("{:?}", error.operation),
                };
                (*server_id, what, error.message.as_str())
            }
            Event::HostInfoUnavailable { server_id, reason } => (
                Some(*server_id),
                "HOST_INFO not read".to_owned(),
                reason.as_str(),
            ),
            Event::TransportState {
                server_id,
                state: TransportState::Failed(reason),
            } => (
                Some(*server_id),
                "connection failed".to_owned(),
                reason.as_str(),
            ),
            Event::TransportState {
                server_id,
                state: TransportState::WebSocketLost { retry_in, reason },
            } => (
                Some(*server_id),
                format!("WebSocket lost, retried in {} ms", retry_in.as_millis()),
                reason.as_str(),
            ),
            Event::Peers {
                server_id,
                result: Err(reason),
                ..
            } => (
                Some(*server_id),
                "peers not read".to_owned(),
                reason.as_str(),
            ),
            Event::Peers {
                server_id,
                result: Ok(_),
                ..
            } => {
                if let Ok(mut log) = self.log.lock()
                    && let Some(e) = log.get_mut(server_id)
                {
                    e.peers_failure = None;
                }
                return;
            }
            _ => return,
        };
        let peers = matches!(event, Event::Peers { .. });
        let server = match self.log.lock() {
            Ok(mut log) => {
                let entry = id.map(|id| log.entry(id).or_default());
                if let Some(e) = entry {
                    if peers && e.peers_failure.as_deref() == Some(reason) {
                        return;
                    }
                    if peers {
                        e.peers_failure = Some(reason.to_owned());
                    }
                    e.server.clone()
                } else {
                    String::new()
                }
            }
            Err(_) => String::new(),
        };
        let server = if server.is_empty() {
            id.map_or_else(|| "no server".to_owned(), |id| format!("{id:?}"))
        } else {
            server
        };
        tracing::warn!(target: "oscq_core::failure", %server, "{what}: {reason}");
    }

    /// The name to send on a new socket of a connection: this client's, when it has one and
    /// the server's `HOST_INFO` declares `CLIENT_NAME`. `None` otherwise: nothing is sent.
    fn client_name_for(&self, id: ServerId, generation: u64) -> Option<Arc<str>> {
        let name = self.client_name.clone()?;
        let conns = self.conns.lock().ok()?;
        let c = conns.get(&id).filter(|c| c.generation == generation)?;
        c.host_info
            .as_ref()
            .is_some_and(HostInfo::takes_client_name)
            .then_some(name)
    }

    /// Records this end of a connection's WebSocket, or that it has none any more.
    fn set_ws_local(&self, id: ServerId, generation: u64, local: Option<SocketAddr>) {
        if let Ok(mut conns) = self.conns.lock()
            && let Some(c) = conns.get_mut(&id).filter(|c| c.generation == generation)
        {
            c.ws_local = local;
        }
    }

    fn error(
        &self,
        server_id: ServerId,
        operation: Operation,
        path: Option<String>,
        message: String,
    ) {
        self.emit(Event::Error {
            server_id: Some(server_id),
            error: UserFacingError {
                operation,
                path,
                message,
            },
        });
    }

    /// Where OSC goes for a server: its `HOST_INFO`, then the user's port if the port is inferred.
    fn destination(
        &self,
        id: ServerId,
        info: &HostInfo,
        client: &OscQueryClient,
    ) -> Result<OscDestination, SendBlocked> {
        let user = self
            .user_ports
            .lock()
            .ok()
            .and_then(|p| p.get(&id).copied());
        info.osc_destination(client.http_host(), client.http_port())
            .map(|d| d.with_user_port(user))
    }

    /// Records the user's port and, on a live connection with its `HOST_INFO`, derives the
    /// destination again and reports it.
    fn set_user_port(&self, id: ServerId, port: Option<u16>) {
        if let Ok(mut ports) = self.user_ports.lock() {
            match port {
                Some(p) => ports.insert(id, p),
                None => ports.remove(&id),
            };
        }
        let current = self.conns.lock().ok().and_then(|c| {
            c.get(&id).and_then(|c| {
                c.host_info
                    .clone()
                    .map(|i| (i, c.host_info_diagnostics.clone(), c.client.clone()))
            })
        });
        let Some((info, diagnostics, client)) = current else {
            return;
        };
        let destination = self.destination(id, &info, &client);
        if let Ok(mut conns) = self.conns.lock()
            && let Some(c) = conns.get_mut(&id)
        {
            c.destination = Some(destination.clone());
        }
        self.emit(Event::HostInfo {
            server_id: id,
            info,
            destination,
            diagnostics,
        });
    }

    fn succeeded(&self, server_id: ServerId, operation: Operation, path: Option<String>) {
        self.emit(Event::Succeeded {
            server_id,
            operation,
            path,
        });
    }

    /// The client of a live connection, if `generation` is still current.
    fn client(&self, id: ServerId, generation: Option<u64>) -> Option<(OscQueryClient, u64)> {
        let conns = self.conns.lock().ok()?;
        let c = conns.get(&id)?;
        if generation.is_some_and(|g| g != c.generation) {
            return None;
        }
        Some((c.client.clone(), c.generation))
    }

    /// The wanted listens of a live connection, if `generation` is still current.
    fn listens(&self, id: ServerId, generation: u64) -> Option<HashSet<String>> {
        let conns = self.conns.lock().ok()?;
        let c = conns.get(&id).filter(|c| c.generation == generation)?;
        Some(c.listens.clone())
    }

    /// Changes the wanted listens of a connection and wakes its WebSocket task.
    fn edit_listens(&self, id: ServerId, edit: impl FnOnce(&mut HashSet<String>)) {
        if let Ok(mut conns) = self.conns.lock()
            && let Some(c) = conns.get_mut(&id)
        {
            edit(&mut c.listens);
            if let Some(w) = &c.ws_wake {
                let _ = w.send(());
            }
        }
    }

    /// Starts a read of `path` on a connection: its client, its generation and the read's
    /// number. When a read of that path is in flight, has it read once more after its answer
    /// and returns `None`: never two reads of a path at once, never a read in flight started
    /// again.
    fn begin_read(&self, id: ServerId, path: &str) -> Option<(OscQueryClient, u64, u64)> {
        let mut conns = self.conns.lock().ok()?;
        let c = conns.get_mut(&id)?;
        if let Some(r) = c.reads.iter_mut().find(|r| r.path == path) {
            r.again = true;
            r.removed = false;
            return None;
        }
        c.last_read += 1;
        let read = c.last_read;
        c.reads.push(Read {
            id: read,
            path: path.to_owned(),
            again: false,
            crossed: None,
            removed: false,
        });
        Some((c.client.clone(), c.generation, read))
    }

    /// What becomes of a read whose answer has arrived. A read that is over leaves the list;
    /// one to be made again stays in it, so that what is asked meanwhile still joins it.
    fn end_read(&self, id: ServerId, generation: u64, read: u64) -> ReadEnd {
        let Ok(mut conns) = self.conns.lock() else {
            return ReadEnd::Gone;
        };
        let Some(c) = conns.get_mut(&id).filter(|c| c.generation == generation) else {
            return ReadEnd::Gone;
        };
        let Some(i) = c.reads.iter().position(|r| r.id == read) else {
            return ReadEnd::Gone;
        };
        let r = &mut c.reads[i];
        if r.crossed.is_some() {
            return ReadEnd::Crossed;
        }
        if std::mem::take(&mut r.again) {
            return ReadEnd::Again(r.path.clone());
        }
        ReadEnd::Done(c.reads.remove(i).path)
    }

    /// Readies a crossed read to go out again: `Err` with the moment to wait for, while a
    /// structure command touched its path less than [`STRUCTURE_QUIET`] before `now`; `Ok` with
    /// the path to read, renamed as the server renamed it, once quiet. `None` when the
    /// connection is gone, or when the server removed the node read: the read is then over.
    fn rearm_read(
        &self,
        id: ServerId,
        generation: u64,
        read: u64,
        now: Instant,
    ) -> Option<Result<String, Instant>> {
        let mut conns = self.conns.lock().ok()?;
        let c = conns.get_mut(&id).filter(|c| c.generation == generation)?;
        let r = c.reads.iter_mut().find(|r| r.id == read)?;
        if let Some(at) = r.crossed {
            let quiet = at + STRUCTURE_QUIET;
            if now < quiet {
                return Some(Err(quiet));
            }
        }
        if r.removed {
            c.reads.retain(|r| r.id != read);
            return None;
        }
        r.crossed = None;
        r.again = false;
        Some(Ok(r.path.clone()))
    }

    /// Queues the reading of the value at `path`. `None` with no connection, or while one of the
    /// same path still waits: made after this request, it answers it too.
    fn queue_value(&self, id: ServerId, path: &str) -> Option<ValueTurn> {
        let mut conns = self.conns.lock().ok()?;
        let c = conns.get_mut(&id)?;
        c.values_waiting.insert(path.to_owned()).then(|| ValueTurn {
            client: c.client.clone(),
            generation: c.generation,
            slots: Arc::clone(&c.value_slots),
            unreached: c.values_unreached,
        })
    }

    /// The reading of `path` has its slot: whether it is still to be made. Not if the connection
    /// was closed or replaced, or if the server was found unreachable while it waited: thousands
    /// of values would each wait out a timeout of their own.
    fn start_value(&self, id: ServerId, path: &str, turn: &ValueTurn) -> bool {
        let Ok(mut conns) = self.conns.lock() else {
            return false;
        };
        let Some(c) = conns
            .get_mut(&id)
            .filter(|c| c.generation == turn.generation)
        else {
            return false;
        };
        c.values_waiting.remove(path);
        c.values_unreached == turn.unreached
    }

    /// Marks the reads in flight that a structure command touches, at, above or below their
    /// path: their answers may predate or follow it. A read of a path that a rename moves, or
    /// of a path below it, follows the rename. A removal at or above a read's path leaves it
    /// nothing to read, until an addition or a rename puts a node there again.
    fn cross_reads(&self, id: ServerId, command: &ServerCommand) {
        let Ok(mut conns) = self.conns.lock() else {
            return;
        };
        let Some(c) = conns.get_mut(&id) else {
            return;
        };
        let now = Instant::now();
        let near = |a: &str, b: &str| ws::is_within(a, b) || ws::is_within(b, a);
        for r in &mut c.reads {
            let crossed = match command {
                ServerCommand::PathChanged(_) => false,
                ServerCommand::PathAdded(p) => {
                    if ws::is_within(&r.path, p) {
                        r.removed = false;
                    }
                    near(p, &r.path)
                }
                ServerCommand::PathRemoved(p) => {
                    if ws::is_within(&r.path, p) {
                        r.removed = true;
                    }
                    near(p, &r.path)
                }
                ServerCommand::PathRenamed { old, new } => {
                    let crossed = near(old, &r.path) || near(new, &r.path);
                    match ws::renamed(&r.path, old, new) {
                        Some(p) => r.path = p,
                        // Another node is moved to this path, or above it.
                        None if ws::is_within(&r.path, new) => r.removed = false,
                        None => {}
                    }
                    crossed
                }
            };
            if crossed {
                r.crossed = Some(now);
            }
        }
    }
}

/// Starts the service on `runtime`. Returns the command sender. The service stops on
/// [`Command::Shutdown`] or when every sender is dropped. It gives no name to servers: see
/// [`spawn_named`].
pub fn spawn(
    runtime: &tokio::runtime::Handle,
    events: flume::Sender<Event>,
    notify: Notify,
) -> flume::Sender<Command> {
    start(runtime, events, notify, None, ClientConfig::default())
}

/// [`spawn`], naming this client: `client_name` is sent with `CLIENT_NAME` on every WebSocket
/// opened to a server that declares the command, each reconnection included (PRD 7.6), and to
/// no other server.
pub fn spawn_named(
    runtime: &tokio::runtime::Handle,
    events: flume::Sender<Event>,
    notify: Notify,
    client_name: &str,
) -> flume::Sender<Command> {
    spawn_configured(
        runtime,
        events,
        notify,
        client_name,
        ClientConfig::default(),
    )
}

/// [`spawn_named`], reading every server over HTTP as `http` says, its size limit included.
pub fn spawn_configured(
    runtime: &tokio::runtime::Handle,
    events: flume::Sender<Event>,
    notify: Notify,
    client_name: &str,
    http: ClientConfig,
) -> flume::Sender<Command> {
    start(runtime, events, notify, Some(Arc::from(client_name)), http)
}

fn start(
    runtime: &tokio::runtime::Handle,
    events: flume::Sender<Event>,
    notify: Notify,
    client_name: Option<Arc<str>>,
    http: ClientConfig,
) -> flume::Sender<Command> {
    let (tx, rx) = flume::unbounded();
    let shared = Shared {
        conns: Arc::new(Mutex::new(HashMap::new())),
        user_ports: Arc::new(Mutex::new(HashMap::new())),
        sender: Arc::new(tokio::sync::Mutex::new(OscUdpSender::new())),
        events,
        notify,
        client_name,
        http,
        log: Arc::new(Mutex::new(HashMap::new())),
    };
    runtime.spawn(run(rx, shared));
    tx
}

async fn run(rx: flume::Receiver<Command>, shared: Shared) {
    let mut generation = 0u64;
    while let Ok(cmd) = rx.recv_async().await {
        match cmd {
            Command::Shutdown => break,
            Command::Connect {
                server_id,
                http_base,
            } => {
                generation += 1;
                if let Ok(mut log) = shared.log.lock() {
                    log.insert(
                        server_id,
                        LogEntry {
                            server: http_base.to_string(),
                            peers_failure: None,
                        },
                    );
                }
                let client = match OscQueryClient::with_config(http_base, shared.http.clone()) {
                    Ok(c) => c,
                    Err(e) => {
                        shared.error(server_id, Operation::Connect, None, e.to_string());
                        shared.emit(Event::TransportState {
                            server_id,
                            state: TransportState::Failed(e.to_string()),
                        });
                        continue;
                    }
                };
                if let Ok(mut conns) = shared.conns.lock() {
                    conns.insert(
                        server_id,
                        Conn {
                            client,
                            host_info: None,
                            host_info_diagnostics: Vec::new(),
                            destination: None,
                            generation,
                            listens: HashSet::new(),
                            ws_wake: None,
                            ws_local: None,
                            reads: Vec::new(),
                            last_read: 0,
                            value_slots: Arc::new(Semaphore::new(VALUE_READS)),
                            values_waiting: HashSet::new(),
                            values_unreached: 0,
                        },
                    );
                }
                tokio::spawn(connect(shared.clone(), server_id, generation));
            }
            Command::Disconnect { server_id } => {
                let removed = shared
                    .conns
                    .lock()
                    .map(|mut c| c.remove(&server_id).is_some())
                    .unwrap_or(false);
                if removed {
                    shared.emit(Event::TransportState {
                        server_id,
                        state: TransportState::Disconnected,
                    });
                }
            }
            Command::SetOscPort { server_id, port } => shared.set_user_port(server_id, port),
            Command::RefreshTree {
                server_id,
                from_path,
            } => {
                if from_path == "/"
                    && let Some((_, generation)) = shared.client(server_id, None)
                {
                    let shared = shared.clone();
                    tokio::spawn(async move {
                        reread_host_info(&shared, server_id, generation).await;
                    });
                }
                tokio::spawn(refresh_tree(shared.clone(), server_id, from_path));
            }
            Command::RefreshValue { server_id, path } => {
                tokio::spawn(refresh_value(shared.clone(), server_id, path));
            }
            Command::SendOsc {
                server_id,
                path,
                signature,
                args,
                refresh_after,
            } => {
                tokio::spawn(send(
                    shared.clone(),
                    server_id,
                    path,
                    signature,
                    args,
                    refresh_after,
                ));
            }
            Command::SendBlock {
                server_id,
                label,
                messages,
            } => {
                tokio::spawn(send_block(shared.clone(), server_id, label, messages));
            }
            Command::Listen { server_id, path } => {
                shared.edit_listens(server_id, |l| {
                    l.insert(path);
                });
            }
            Command::Ignore { server_id, path } => {
                shared.edit_listens(server_id, |l| {
                    l.remove(&path);
                });
            }
            Command::RefreshPeers { server_id, quiet } => {
                tokio::spawn(refresh_peers(shared.clone(), server_id, quiet));
            }
        }
    }
}

async fn connect(shared: Shared, id: ServerId, generation: u64) {
    shared.emit(Event::TransportState {
        server_id: id,
        state: TransportState::Connecting,
    });
    let Some((client, _)) = shared.client(id, Some(generation)) else {
        return;
    };
    let mut ws_address = (client.http_host().to_owned(), client.http_port(), false);
    // A server not reached says nothing about its HOST_INFO: what it declared before stands,
    // and the failure is the connection's. Reported only if the tree is then loaded.
    let mut unreached_host_info = None;
    match client.fetch_host_info().await {
        Ok((info, diagnostics)) => {
            ws_address = info.websocket_address(client.http_host(), client.http_port());
            let destination = shared.destination(id, &info, &client);
            if let Ok(mut conns) = shared.conns.lock() {
                match conns.get_mut(&id) {
                    Some(c) if c.generation == generation => {
                        c.host_info = Some(info.clone());
                        c.host_info_diagnostics = diagnostics.clone();
                        c.destination = Some(destination.clone())
                    }
                    _ => return,
                }
            }
            shared.emit(Event::HostInfo {
                server_id: id,
                info,
                destination,
                diagnostics,
            });
        }
        Err(e) if e.is_unreachable() => unreached_host_info = Some(e.to_string()),
        Err(e) => shared.emit(Event::HostInfoUnavailable {
            server_id: id,
            reason: e.to_string(),
        }),
    }
    match client.fetch_tree("/").await {
        Ok(doc) => {
            if shared.client(id, Some(generation)).is_none() {
                return;
            }
            if let Some(reason) = unreached_host_info {
                shared.emit(Event::HostInfoUnavailable {
                    server_id: id,
                    reason,
                });
            }
            shared.emit(Event::TreeLoaded {
                server_id: id,
                raw: Arc::from(doc.raw),
                report: doc.report,
            });
            shared.emit(Event::TransportState {
                server_id: id,
                state: TransportState::HttpOnly,
            });
            shared.succeeded(id, Operation::Connect, None);
            websocket(shared, id, generation, ws_address).await;
        }
        Err(e) => {
            // An attempt replaced by a newer one reports nothing: its failure is not the server's
            // state any more.
            if shared.client(id, Some(generation)).is_none() {
                return;
            }
            shared.error(id, Operation::Connect, Some("/".to_owned()), e.to_string());
            shared.emit(Event::TransportState {
                server_id: id,
                state: TransportState::Failed(e.to_string()),
            });
        }
    }
}

/// Reads the subtree at `path`, unless a read of it is in flight, which this request then joins
/// (see [`Shared::begin_read`]). An answer that a structure command crossed is dropped, and the
/// path, as renamed since, read again once quiet.
async fn refresh_tree(shared: Shared, id: ServerId, path: String) {
    let Some((client, generation, read)) = shared.begin_read(id, &path) else {
        return;
    };
    let mut path = path;
    loop {
        tracing::debug!(target: "oscq_core::read", server = ?id, %path, "subtree read");
        let result = client.fetch_tree(&path).await;
        match shared.end_read(id, generation, read) {
            ReadEnd::Gone => return,
            ReadEnd::Done(at) => {
                report_read(&shared, id, at, result);
                return;
            }
            ReadEnd::Again(at) => {
                report_read(&shared, id, at.clone(), result);
                path = at;
            }
            ReadEnd::Crossed => loop {
                match shared.rearm_read(id, generation, read, Instant::now()) {
                    None => return,
                    Some(Err(quiet)) => tokio::time::sleep_until(quiet.into()).await,
                    Some(Ok(p)) => {
                        path = p;
                        break;
                    }
                }
            },
        }
    }
}

/// Reports a subtree read: the document read at `path`, or why it could not be read.
fn report_read(shared: &Shared, id: ServerId, path: String, result: Result<Document, ClientError>) {
    match result {
        Ok(doc) => {
            shared.emit(Event::SubtreeLoaded {
                server_id: id,
                path: path.clone(),
                raw: Arc::from(doc.raw),
                report: doc.report,
            });
            shared.succeeded(id, Operation::LoadTree, Some(path));
        }
        Err(e) => shared.error(id, Operation::LoadTree, Some(path), e.to_string()),
    }
}

/// Reads the value at `path`, in its turn: see [`VALUE_READS`].
async fn refresh_value(shared: Shared, id: ServerId, path: String) {
    let Some(turn) = shared.queue_value(id, &path) else {
        return;
    };
    // Held until the answer is reported, a failure included.
    let Ok(_slot) = turn.slots.acquire().await else {
        return;
    };
    if !shared.start_value(id, &path, &turn) {
        return;
    }
    match turn.client.fetch_attribute(&path, "VALUE").await {
        Ok(value) if shared.client(id, Some(turn.generation)).is_some() => {
            shared.emit(Event::ValueChanged {
                server_id: id,
                path: path.clone(),
                value,
            });
            shared.succeeded(id, Operation::ReadValue, Some(path));
        }
        Ok(_) => {}
        Err(e) => {
            if e.is_unreachable()
                && let Ok(mut conns) = shared.conns.lock()
                && let Some(c) = conns.get_mut(&id)
                && c.generation == turn.generation
            {
                c.values_unreached += 1;
            }
            shared.error(id, Operation::ReadValue, Some(path), e.to_string());
        }
    }
}

/// `?PEERS` on one server, answered by one [`Event::Peers`]. The request is made only to a
/// connected server whose `HOST_INFO` declares the extension (PRD 7.6); otherwise the answer is
/// the reason. An answer for a connection that was closed or replaced meanwhile is dropped.
async fn refresh_peers(shared: Shared, id: ServerId, quiet: bool) {
    let report = |result: Result<PeersReading, String>| {
        let event = Event::Peers {
            server_id: id,
            at: Instant::now(),
            result,
        };
        if quiet {
            shared.emit_quiet(event);
        } else {
            shared.emit(event);
        }
    };
    let context = shared.conns.lock().ok().and_then(|c| {
        c.get(&id).map(|c| {
            let declared = c.host_info.as_ref().is_some_and(HostInfo::publishes_peers);
            (c.client.clone(), c.generation, declared)
        })
    });
    let Some((client, generation, declared)) = context else {
        return report(Err("not connected".to_owned()));
    };
    if !declared {
        return report(Err(
            "the server does not declare PEERS in its HOST_INFO".to_owned()
        ));
    }
    let result = client.fetch_peers().await;
    // This application's own socket on that server, as it is now that the answer is here.
    let local = shared.conns.lock().ok().and_then(|c| {
        c.get(&id)
            .filter(|c| c.generation == generation)
            .map(|c| c.ws_local)
    });
    let Some(local) = local else {
        return;
    };
    report(match result {
        Ok((peers, diagnostics)) => {
            for d in &diagnostics {
                tracing::debug!(kind = ?d.kind, "PEERS diagnostic");
            }
            let this_client = local.and_then(|l| peers.client_at(l));
            Ok(PeersReading { peers, this_client })
        }
        Err(e) => Err(e.to_string()),
    });
}

async fn send(
    shared: Shared,
    id: ServerId,
    path: OscPath,
    signature: TypeSignature,
    args: Vec<OscType>,
    refresh_after: bool,
) {
    let Some(record) = send_one(&shared, id, &path, &signature, args).await else {
        return;
    };
    let p = record.path.clone();
    shared.emit(Event::TrafficLogged(record));
    shared.succeeded(id, Operation::Send, Some(p.clone()));
    if refresh_after {
        refresh_value(shared, id, p).await;
    }
}

/// Sends every message of a block, then logs those sent as one entry. A message that cannot be
/// sent is reported as `SendOsc` reports it and left out of the block; with none sent, there is
/// no entry.
async fn send_block(shared: Shared, id: ServerId, label: String, messages: Vec<BlockMessage>) {
    let mut sent = Vec::with_capacity(messages.len());
    let mut refresh = Vec::new();
    for m in messages {
        if let Some(record) = send_one(&shared, id, &m.path, &m.signature, m.args).await {
            if m.refresh_after {
                refresh.push(record.path.clone());
            }
            sent.push(record);
        }
    }
    if sent.is_empty() {
        return;
    }
    let paths: Vec<String> = sent.iter().map(|r| r.path.clone()).collect();
    shared.emit(Event::TrafficLogged(TrafficRecord {
        at: Instant::now(),
        server_id: id,
        direction: Direction::Out,
        path: label,
        type_tags: String::new(),
        args: Vec::new(),
        block: sent,
    }));
    for p in paths {
        shared.succeeded(id, Operation::Send, Some(p));
    }
    for p in refresh {
        tokio::spawn(refresh_value(shared.clone(), id, p));
    }
}

/// Coerces, encodes and sends one message. Returns its log record, or reports why it was not
/// sent.
async fn send_one(
    shared: &Shared,
    id: ServerId,
    path: &OscPath,
    signature: &TypeSignature,
    args: Vec<OscType>,
) -> Option<TrafficRecord> {
    let p = path.as_str().to_owned();
    let fail = |message: String| {
        shared.error(id, Operation::Send, Some(p.clone()), message);
        None
    };
    let destination = shared
        .conns
        .lock()
        .ok()
        .and_then(|c| c.get(&id).map(|c| c.destination.clone()));
    let destination = match destination {
        None => return fail("not connected".to_owned()),
        Some(None) => {
            return fail("HOST_INFO unavailable: the server is not controllable".to_owned());
        }
        Some(Some(Err(blocked))) => return fail(blocked.to_string()),
        Some(Some(Ok(d))) => d,
    };
    let args = match coerce_args(signature, args) {
        Ok(a) => a,
        Err(e) => return fail(e.to_string()),
    };
    let bytes = match encode_message(path, args.clone()) {
        Ok(b) => b,
        Err(e) => return fail(e.to_string()),
    };
    let sent = shared
        .sender
        .lock()
        .await
        .send_to(&destination, &bytes)
        .await;
    if let Err(e) = sent {
        return fail(e.to_string());
    }
    Some(TrafficRecord {
        at: Instant::now(),
        server_id: id,
        direction: Direction::Out,
        path: p,
        type_tags: type_tags(&args),
        args,
        block: Vec::new(),
    })
}

/// Why a WebSocket session ended.
enum SessionEnd {
    /// The connection was closed or replaced by the UI.
    Stopped,
    /// The socket failed or the server closed it.
    Lost(String),
}

/// The WebSocket of one connection, for as long as the connection lives. When the server did not
/// advertise `WS_IP` or `WS_PORT`, a single attempt is made on the HTTP address and its failure
/// is silent: values stay on refresh only. Once a socket has opened, or when the address was
/// advertised, every loss is retried with backoff and every listen is sent again. Each socket is
/// reported open, then live only once the server has sent something on it.
///
/// A socket lost may be a server that restarted, and what it declared before may hold no more:
/// its `HOST_INFO` is read again before every retry, for the address to retry, and once a socket
/// is open again (see [`reread_host_info`]).
async fn websocket(
    shared: Shared,
    id: ServerId,
    generation: u64,
    (host, port, mut advertised): (String, u16, bool),
) {
    let mut url = ws::ws_url(&host, port);
    let (wake_tx, wake) = flume::unbounded();
    match shared.conns.lock() {
        Ok(mut conns) => match conns.get_mut(&id) {
            Some(c) if c.generation == generation => c.ws_wake = Some(wake_tx),
            _ => return,
        },
        Err(_) => return,
    }
    let seed = std::collections::hash_map::RandomState::new();
    let mut attempt = 0u32;
    let mut opened_before = false;
    loop {
        let reason = match open_websocket(&url).await {
            Ok(stream) => {
                if shared.client(id, Some(generation)).is_none() {
                    return;
                }
                attempt = 0;
                shared.emit(Event::TransportState {
                    server_id: id,
                    state: TransportState::WebSocketOpen,
                });
                // Changes made while the socket was down were never pushed: reload once.
                if opened_before {
                    // Read before this socket opened, HOST_INFO may be missing, or be the one of
                    // a server that was stopping: the one that accepted it says it now.
                    let service = shared.clone();
                    tokio::spawn(async move {
                        reread_host_info(&service, id, generation).await;
                    });
                    tokio::spawn(refresh_tree(shared.clone(), id, "/".to_owned()));
                }
                opened_before = true;
                shared.set_ws_local(id, generation, local_address(&stream));
                let end = session(&shared, id, generation, stream, &wake).await;
                shared.set_ws_local(id, generation, None);
                match end {
                    SessionEnd::Stopped => return,
                    SessionEnd::Lost(r) => r,
                }
            }
            Err(e) if !advertised && !opened_before => {
                tracing::debug!(%url, error = %e, "no WebSocket, values on refresh only");
                return;
            }
            Err(e) => e,
        };
        if shared.client(id, Some(generation)).is_none() {
            return;
        }
        let jitter = (seed.hash_one((id, attempt)) >> 11) as f64 / (1u64 << 53) as f64;
        let retry_in = ws::backoff(attempt, jitter);
        attempt = attempt.saturating_add(1);
        shared.emit(Event::TransportState {
            server_id: id,
            state: TransportState::WebSocketLost { retry_in, reason },
        });
        let deadline = tokio::time::Instant::now() + retry_in;
        loop {
            match tokio::time::timeout_at(deadline, wake.recv_async()).await {
                Err(_) => break,
                Ok(Err(_)) => return,
                Ok(Ok(())) => {}
            }
        }
        if let Some((host, port, declared)) = reread_host_info(&shared, id, generation).await {
            url = ws::ws_url(&host, port);
            advertised = declared;
        }
    }
}

/// Reads the `HOST_INFO` of a connection again and, when it says something else than before,
/// derives the OSC destination from it and reports it. Gives the address of the WebSocket, or
/// `None` when nothing was read: what the server declared before then stands.
async fn reread_host_info(
    shared: &Shared,
    id: ServerId,
    generation: u64,
) -> Option<(String, u16, bool)> {
    let (client, _) = shared.client(id, Some(generation))?;
    let (info, diagnostics) = match client.fetch_host_info().await {
        Ok(read) => read,
        Err(e) => {
            tracing::debug!(server = ?id, error = %e, "HOST_INFO not read again");
            return None;
        }
    };
    let address = info.websocket_address(client.http_host(), client.http_port());
    let destination = shared.destination(id, &info, &client);
    {
        let mut conns = shared.conns.lock().ok()?;
        let c = conns.get_mut(&id).filter(|c| c.generation == generation)?;
        if c.host_info.as_ref() == Some(&info) {
            return Some(address);
        }
        c.host_info = Some(info.clone());
        c.host_info_diagnostics = diagnostics.clone();
        c.destination = Some(destination.clone());
    }
    shared.emit(Event::HostInfo {
        server_id: id,
        info,
        destination,
        diagnostics,
    });
    Some(address)
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn open_websocket(url: &str) -> Result<WsStream, String> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(ws::MAX_MESSAGE))
        .max_frame_size(Some(ws::MAX_MESSAGE));
    let connect = tokio_tungstenite::connect_async_with_config(url, Some(config), true);
    match tokio::time::timeout(WS_CONNECT_TIMEOUT, connect).await {
        Ok(Ok((stream, _))) => Ok(stream),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!(
            "no answer within {} s",
            WS_CONNECT_TIMEOUT.as_secs()
        )),
    }
}

/// This end of an open WebSocket. OSCQuery sockets are plain `ws://`: a wrapped stream gives
/// no address here, and the connection is then not looked for among a server's clients.
fn local_address(stream: &WsStream) -> Option<SocketAddr> {
    match stream.get_ref() {
        tokio_tungstenite::MaybeTlsStream::Plain(tcp) => tcp.local_addr().ok(),
        _ => None,
    }
}

/// Same as the HTTP connect timeout.
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// One open WebSocket: keeps the server's listens equal to the wanted set, and turns what the
/// server sends into events.
async fn session(
    shared: &Shared,
    id: ServerId,
    generation: u64,
    stream: WsStream,
    wake: &flume::Receiver<()>,
) -> SessionEnd {
    let (mut sink, mut incoming) = stream.split();
    // PRD 7.6: once on every socket, the first one and each reconnection, since a new socket is
    // a new client to the server; and only to a server that declares the command.
    if let Some(name) = shared.client_name_for(id, generation)
        && let Err(e) = sink.send(Message::text(ws::client_name_text(&name))).await
    {
        return SessionEnd::Lost(e.to_string());
    }
    // What this server has been asked to send. Empty on a new socket: the server forgot.
    let mut sent: HashSet<String> = HashSet::new();
    let mut sync_needed = true;
    // Whether this socket has carried anything from the server; live is claimed only then.
    let mut heard = false;
    loop {
        if std::mem::take(&mut sync_needed) {
            let Some(wanted) = shared.listens(id, generation) else {
                let _ = sink.close().await;
                return SessionEnd::Stopped;
            };
            let mut frames: Vec<String> = wanted
                .difference(&sent)
                .map(|p| ws::listen_text(p))
                .collect();
            frames.extend(sent.difference(&wanted).map(|p| ws::ignore_text(p)));
            for f in frames {
                if let Err(e) = sink.feed(Message::text(f)).await {
                    return SessionEnd::Lost(e.to_string());
                }
            }
            if let Err(e) = sink.flush().await {
                return SessionEnd::Lost(e.to_string());
            }
            sent = wanted;
        }
        tokio::select! {
            w = wake.recv_async() => match w {
                Ok(()) => {
                    while wake.try_recv().is_ok() {}
                    sync_needed = true;
                }
                Err(_) => {
                    let _ = sink.close().await;
                    return SessionEnd::Stopped;
                }
            },
            m = incoming.next() => match m {
                None | Some(Ok(Message::Close(_))) => {
                    return SessionEnd::Lost("closed by the server".to_owned());
                }
                Some(Err(e)) => return SessionEnd::Lost(e.to_string()),
                Some(Ok(Message::Text(t))) => {
                    on_text(shared, id, t.as_str(), &mut sent, &mut heard)
                }
                Some(Ok(Message::Binary(b))) => on_binary(shared, id, &b, &mut heard),
                Some(Ok(_)) => {}
            },
        }
    }
}

/// The first valid frame from the server on a socket proves it notifies: say so before the
/// frame's own events.
fn heard_from(shared: &Shared, id: ServerId, heard: &mut bool) {
    if !std::mem::replace(heard, true) {
        shared.emit(Event::TransportState {
            server_id: id,
            state: TransportState::WebSocketLive,
        });
    }
}

/// A structure command: the reads in flight that it touches are crossed, listens are kept where
/// the server keeps them, and only what is new to this client is read. A removal and a rename
/// read nothing: the local tree applies them where it is.
fn on_text(
    shared: &Shared,
    id: ServerId,
    text: &str,
    sent: &mut HashSet<String>,
    heard: &mut bool,
) {
    let command = match ws::parse_server_text(text) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "WebSocket text frame ignored");
            return;
        }
    };
    heard_from(shared, id, heard);
    shared.cross_reads(id, &command);
    let read = |path: String| {
        tokio::spawn(refresh_tree(shared.clone(), id, path));
    };
    match command {
        ServerCommand::PathChanged(path) => read(path),
        ServerCommand::PathAdded(path) => {
            // The node added, not its parent: the parent's other children have not changed,
            // and on a server of thousands of them the parent weighs tens of megabytes.
            read(path.clone());
            shared.emit(Event::PathAdded {
                server_id: id,
                path,
            });
        }
        ServerCommand::PathRemoved(path) => {
            // The server forgets listens on removed methods.
            sent.retain(|p| !ws::is_within(p, &path));
            shared.edit_listens(id, |l| l.retain(|p| !ws::is_within(p, &path)));
            shared.emit(Event::PathRemoved {
                server_id: id,
                path,
            });
        }
        ServerCommand::PathRenamed { old, new } => {
            // Listens follow the rename on both sides (proposal, PATH_RENAMED). Nothing is
            // read: reading the parents again turned a track inserted at the head of a large
            // project into thousands of reads of the whole parent, each holding up a server
            // that answers HTTP on one thread, for every one of its clients.
            let rename = |set: &mut HashSet<String>| {
                *set = set
                    .drain()
                    .map(|p| ws::renamed(&p, &old, &new).unwrap_or(p))
                    .collect();
            };
            rename(sent);
            shared.edit_listens(id, rename);
            shared.emit(Event::PathRenamed {
                server_id: id,
                old,
                new,
            });
        }
    }
}

/// An OSC packet: each message is a value update for its path, and is logged.
fn on_binary(shared: &Shared, id: ServerId, bytes: &[u8], heard: &mut bool) {
    let messages = match ws::decode_osc(bytes) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(error = %e, "WebSocket binary frame ignored");
            return;
        }
    };
    heard_from(shared, id, heard);
    for m in messages {
        shared.emit(Event::ValueChanged {
            server_id: id,
            path: m.addr.clone(),
            value: AttributeReply::Value(ws::args_to_json(&m.args)),
        });
        shared.emit(Event::TrafficLogged(TrafficRecord {
            at: Instant::now(),
            server_id: id,
            direction: Direction::In,
            path: m.addr,
            type_tags: type_tags(&m.args),
            args: m.args,
            block: Vec::new(),
        }));
    }
}

/// The type tag string of encoded arguments, `[` and `]` around arrays.
pub fn type_tags(args: &[OscType]) -> String {
    let mut out = String::new();
    for a in args {
        match a {
            OscType::Int(_) => out.push('i'),
            OscType::Float(_) => out.push('f'),
            OscType::String(_) => out.push('s'),
            OscType::Blob(_) => out.push('b'),
            OscType::Time(_) => out.push('t'),
            OscType::Long(_) => out.push('h'),
            OscType::Double(_) => out.push('d'),
            OscType::Char(_) => out.push('c'),
            OscType::Color(_) => out.push('r'),
            OscType::Midi(_) => out.push('m'),
            OscType::Bool(true) => out.push('T'),
            OscType::Bool(false) => out.push('F'),
            OscType::Array(a) => {
                out.push('[');
                out.push_str(&type_tags(&a.content));
                out.push(']');
            }
            OscType::Nil => out.push('N'),
            OscType::Inf => out.push('I'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rosc::OscArray;

    #[test]
    fn tags_of_encoded_arguments() {
        let args = vec![
            OscType::Int(1),
            OscType::Array(OscArray {
                content: vec![OscType::Float(1.0), OscType::String("x".into())],
            }),
            OscType::Bool(false),
            OscType::Inf,
            OscType::Nil,
        ];
        assert_eq!(type_tags(&args), "i[fs]FIN");
    }
}
