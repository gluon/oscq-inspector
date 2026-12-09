//! Application state, owned by the UI thread, changed only by applying network events and by the
//! user. No I/O here.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use oscq_core::document::parse_value;
use oscq_core::ws::{is_within, parent_path, renamed};
use oscq_core::{
    AttributeReply, Diagnostic, DiscoveredServer, Event, HostInfo, Node, Origin, OscDestination,
    PeerClient, Peers, Renamed, SendBlocked, ServerId, TransportState, UserFacingError,
};
use rosc::OscType;

use crate::traffic::TrafficLog;
use crate::tree;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnState {
    Idle,
    Connecting,
    /// Tree loaded over HTTP; values on refresh only.
    Connected,
    Failed(String),
    Disconnected,
}

/// The WebSocket of a connected server.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum WsState {
    /// None: values on refresh only.
    #[default]
    Absent,
    /// Accepted by the server, nothing received on it yet. A server may accept and never
    /// notify (Max 9): values are on refresh only as far as has been observed.
    Open,
    /// The server has sent at least one notification or value on this socket.
    Live,
    /// Lost or refused, retried after `retry_in`.
    Lost { retry_in: Duration, reason: String },
}

/// A body received on its own, exactly as it arrived.
#[derive(Debug, Clone)]
pub struct RawBody {
    pub text: Arc<str>,
    /// How many renames [`TreeState::renames`] held when it arrived: the later ones are not in
    /// it, and a node they moved is in it under the path it had before them.
    pub since: usize,
}

#[derive(Debug, Default)]
pub struct TreeState {
    pub root: Node,
    /// The body of the root document, exactly as received.
    pub raw: Arc<str>,
    /// Bodies of subtrees fetched on their own, by the full path of their node as it is now.
    pub raw_subtrees: HashMap<String, RawBody>,
    /// The renames the server announced since the tree loaded that moved a node here, in order,
    /// old path then new. They are applied in place, so the bodies received before them hold
    /// the nodes they moved under their former paths: undone from the last, they lead from a
    /// node's path now back to the one it had in a body ([`TreeState::received_path`]).
    pub renames: Vec<(String, String)>,
    /// A change made in place, a rename, a removal or a node put in, has left `paths` and
    /// `nodes` behind. [`TreeState::settle`] rebuilds them once for a burst, where rebuilding
    /// them after each of the 4 478 renames of a track inserted then removed at the head of
    /// 2 240 would hold the window for minutes.
    pub unsettled: bool,
    pub expanded: HashSet<String>,
    /// Containers whose subtree has been fetched since the tree loaded.
    pub fetched: HashSet<String>,
    /// Values sent and not yet replaced by a value read from the server, drawn as unconfirmed.
    /// On a node that cannot be read, they stay until the next send.
    pub pending: HashMap<String, Vec<OscType>>,
    /// Paths whose value query answered 204 or an empty object.
    pub unavailable: HashSet<String>,
    pub diagnostics: Vec<Diagnostic>,
    /// Bumped on every structural change, so derived views know to rebuild.
    pub version: u64,
    /// Every node by full path, rebuilt on each structural change: a pushed value finds its node
    /// without walking the tree.
    pub paths: HashMap<String, tree::NodeIndex>,
    /// Every node, the root included, counted on each structural change rather than per frame.
    pub nodes: usize,
}

impl TreeState {
    fn reindex(&mut self) {
        self.paths = tree::index_paths(&self.root);
        self.nodes = self.root.count();
        self.unsettled = false;
    }

    /// Rebuilds what changes made in place left behind, once for all of them.
    pub fn settle(&mut self) {
        if self.unsettled {
            self.reindex();
        }
    }

    pub fn node(&self, path: &str) -> Option<&Node> {
        if self.unsettled {
            return self.root.at(path);
        }
        self.paths
            .get(path)
            .and_then(|i| tree::node_at(&self.root, i))
    }

    fn node_mut(&mut self, path: &str) -> Option<&mut Node> {
        if self.unsettled {
            return self.root.at_mut(path);
        }
        let index = self.paths.get(path)?;
        tree::node_at_mut(&mut self.root, index)
    }

    /// The path the node now at `path` had in a body received when [`TreeState::renames`] held
    /// `since` renames: the renames made since then, undone from the last.
    pub fn received_path(&self, path: &str, since: usize) -> String {
        let mut p = path.to_owned();
        for (old, new) in self.renames.get(since..).unwrap_or_default().iter().rev() {
            if let Some(before) = renamed(&p, new, old) {
                p = before;
            }
        }
        p
    }
}

/// One reading of a server's `?PEERS` (PRD 7.6): what it published, and when.
#[derive(Debug, Clone, PartialEq)]
pub struct PeersSnapshot {
    /// When the answer arrived, on the monotonic clock: what its age is counted from.
    pub at: Instant,
    /// The same moment on the wall clock, for the places that say a time rather than an age.
    pub wall: SystemTime,
    /// The reply, each client's `LISTEN` sorted and without repeats, so that one address is
    /// looked up in it without walking it.
    pub peers: Peers,
    /// The client that is this application's own WebSocket on that server, when it is there.
    pub this_client: Option<usize>,
}

impl PeersSnapshot {
    /// The clients other than this application that listen to exactly `path`. `LISTEN` is not
    /// recursive (PRD 7.4): a listener of `/foo` is not one of `/foo/bar`, and an address that
    /// only starts like `path` is another address.
    pub fn listeners<'a>(&'a self, path: &'a str) -> impl Iterator<Item = &'a PeerClient> + 'a {
        self.peers
            .clients
            .iter()
            .enumerate()
            .filter(move |(i, c)| {
                Some(*i) != self.this_client
                    && c.listen
                        .as_ref()
                        .is_some_and(|l| l.binary_search_by(|p| p.as_str().cmp(path)).is_ok())
            })
            .map(|(_, c)| c)
    }
}

/// How a client is called where it is listed: by the name it gave, or, having given none, as
/// an unnamed client at its address and port. It is never given another's name (PRD 9.10).
pub fn client_label(c: &PeerClient) -> String {
    match &c.name {
        Some(name) => name.clone(),
        None => format!("unnamed client {}", ip_port(&c.ip, c.port)),
    }
}

/// A failure's reason without the address of the request it names, for a place that already
/// says which server it is and which request failed: "answered HTTP 500" for
/// "http://10.0.0.2:5000/?PEERS answered HTTP 500". The reason whole stays on hover.
pub fn short_reason(reason: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    for word in reason.split_whitespace() {
        if word.starts_with("http://") || word.starts_with("https://") {
            if matches!(words.last().map(String::as_str), Some("from" | "to")) {
                words.pop();
            }
            // Its punctuation stays, on the word before it.
            if let Some(last) = words.last_mut()
                && word.ends_with(':')
            {
                last.push(':');
            }
            continue;
        }
        words.push(word.to_owned());
    }
    if words.is_empty() {
        reason.to_owned()
    } else {
        words.join(" ")
    }
}

/// `ip:port`, with brackets around an IPv6 address.
pub fn ip_port(ip: &str, port: u16) -> String {
    if ip.contains(':') && !ip.starts_with('[') {
        format!("[{ip}]:{port}")
    } else {
        format!("{ip}:{port}")
    }
}

/// What this application holds of a server's peers.
#[derive(Debug, Default)]
pub struct PeersState {
    /// The last reading that succeeded.
    pub snapshot: Option<PeersSnapshot>,
    /// Why the last attempt failed, when it did. A later success clears it.
    pub failure: Option<String>,
    /// A reading was asked for and its answer has not arrived: no other is asked meanwhile.
    pub asked: bool,
}

/// What is known of a server's peers, and so what the map and the tree may say of them.
#[derive(Debug, PartialEq)]
pub enum PeersView<'a> {
    /// Not connected, and nothing was ever read: nothing is known, its declaration included.
    NotConnected,
    /// Connected, but its `HOST_INFO` is not in hand: what it declares is not known.
    HostInfoUnknown,
    /// Its `HOST_INFO` does not declare `PEERS`: it publishes none, and is asked for none.
    NotPublished,
    /// It declares `PEERS`, and no reading has been made.
    NotRead,
    /// It declares `PEERS`, and no reading has succeeded: why the last one failed.
    Failed(&'a str),
    /// The last reading that succeeded, and why a later one failed, if one did.
    Read {
        snapshot: &'a PeersSnapshot,
        failure: Option<&'a str>,
    },
}

#[derive(Debug)]
pub struct ServerEntry {
    pub server: DiscoveredServer,
    pub conn: ConnState,
    pub host_info: Option<HostInfo>,
    pub destination: Option<Result<OscDestination, SendBlocked>>,
    pub host_info_error: Option<String>,
    /// What the parser found unusable in that `HOST_INFO`. Empty until one has arrived, and
    /// emptied again when the server stops answering: a warning outlives nothing it came with.
    pub host_info_diagnostics: Vec<Diagnostic>,
    pub tree: Option<TreeState>,
    pub traffic: TrafficLog,
    pub last_error: Option<UserFacingError>,
    pub ws: WsState,
    /// Methods the network service has been asked to `LISTEN` to on this connection.
    pub listening: HashSet<String>,
    pub peers: PeersState,
}

impl ServerEntry {
    pub fn new(server: DiscoveredServer) -> Self {
        Self {
            server,
            conn: ConnState::Idle,
            host_info: None,
            destination: None,
            host_info_error: None,
            host_info_diagnostics: Vec::new(),
            tree: None,
            traffic: TrafficLog::default(),
            last_error: None,
            ws: WsState::Absent,
            listening: HashSet::new(),
            peers: PeersState::default(),
        }
    }

    /// The server declares `PEERS` in the `HOST_INFO` of this connection (PRD 7.6). Only then
    /// is it asked for its peers, and only then is anything it said of them shown.
    pub fn publishes_peers(&self) -> bool {
        self.host_info
            .as_ref()
            .is_some_and(HostInfo::publishes_peers)
    }

    /// Its peers may be read now: connected, and declaring them.
    pub fn peers_readable(&self) -> bool {
        self.conn == ConnState::Connected && self.publishes_peers()
    }

    /// What is known of its peers. A reading is shown only for a server that declares `PEERS`,
    /// or that declared it on a connection since closed: a server connected now whose
    /// `HOST_INFO` declares nothing has no peers to show, whatever was read before.
    pub fn peers_view(&self) -> PeersView<'_> {
        let connected = self.conn == ConnState::Connected;
        if connected && self.host_info.is_none() {
            return PeersView::HostInfoUnknown;
        }
        if connected && !self.publishes_peers() {
            return PeersView::NotPublished;
        }
        match (&self.peers.snapshot, &self.peers.failure) {
            (Some(snapshot), failure) => PeersView::Read {
                snapshot,
                failure: failure.as_deref(),
            },
            (None, _) if !connected => PeersView::NotConnected,
            (None, Some(reason)) => PeersView::Failed(reason),
            (None, None) => PeersView::NotRead,
        }
    }

    /// `host:port`, the key used in the config.
    pub fn key(&self) -> String {
        host_port(&self.server)
    }

    /// What the server is called wherever the window names it: the `NAME` its `HOST_INFO`
    /// declares, however it came into the list (CLAUDE.md law 2); the name it was found or
    /// entered under when it declares none or an empty one. Its address comes second.
    pub fn declared_name(&self) -> &str {
        self.host_info
            .as_ref()
            .and_then(|h| h.name.as_deref())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(&self.server.name)
    }

    /// The proposal: absent `ACCESS` is readable only if `VALUE` is listed in `EXTENSIONS`.
    pub fn value_supported(&self) -> bool {
        self.host_info.as_ref().is_some_and(|h| h.supports("VALUE"))
    }

    /// Why nothing can be sent to this server, if anything prevents it. A connection that is not
    /// up blocks every send, whatever the nodes declare: their access stays the server's.
    pub fn send_blocked(&self) -> Option<String> {
        match &self.conn {
            ConnState::Connected => {}
            ConnState::Failed(reason) => return Some(format!("not connected: {reason}")),
            ConnState::Connecting => return Some("connecting".to_owned()),
            ConnState::Idle | ConnState::Disconnected => return Some("not connected".to_owned()),
        }
        match (&self.destination, &self.host_info_error) {
            (Some(Ok(d)), _) => d.check_sendable().err().map(|e| e.to_string()),
            (Some(Err(e)), _) => Some(e.to_string()),
            (None, Some(e)) => Some(format!("HOST_INFO unavailable: {e}")),
            (None, None) => Some("HOST_INFO not received yet".to_owned()),
        }
    }
}

/// Whether a freshly loaded document settles the value sent to `path`: only a value actually
/// read does, which a node that cannot be read never carries. A node gone from the tree drops it.
fn settled(root: &Node, path: &str, value_supported: bool) -> bool {
    root.find(path)
        .is_none_or(|n| n.effective_access(value_supported).readable() && n.value.is_some())
}

pub fn host_port(s: &DiscoveredServer) -> String {
    if s.host.contains(':') {
        format!("[{}]:{}", s.host, s.port)
    } else {
        format!("{}:{}", s.host, s.port)
    }
}

/// What this machine's queries met, as discovery found it.
///
/// The window may say that nothing is on the network only in [`LocalNetwork::Heard`]: in the
/// others nothing has answered, and saying "none found" would be a claim about a network this
/// application may never have reached (CLAUDE.md law 1). A send the system takes is not such an
/// answer, which is what [`LocalNetwork::Asked`] and [`LocalNetwork::Unanswered`] exist to say.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LocalNetwork {
    /// Discovery has not reported yet, in the first moments of a launch.
    #[default]
    Unknown,
    /// The system refused to send, in its own words. On macOS this is what a local network
    /// permission that is denied, or not yet decided, looks like for the first seconds.
    Refused(String),
    /// The system took a query. Whether it left this machine is not known.
    Asked,
    /// Queries keep going out and nothing has answered from any interface but loopback.
    Unanswered,
    /// Something answered from the local network: it is reachable, and what is not found now
    /// really is not answering.
    Heard,
}

#[derive(Debug, Default)]
pub struct AppState {
    pub servers: Vec<ServerEntry>,
    pub selected: Option<ServerId>,
    /// Errors not tied to a server.
    pub global_error: Option<String>,
    /// Whether discovery can reach the network at all.
    pub local_network: LocalNetwork,
    /// Subtrees to read, asked for by the events applied: what the server holds at a path a
    /// node was renamed to from a path this tree did not hold, or the parent of a rename that
    /// found this tree parted from the server's. The UI takes them and sends a
    /// [`oscq_core::Command::RefreshTree`] for each.
    pub reads: Vec<(ServerId, String)>,
}

impl AppState {
    pub fn entry(&self, id: ServerId) -> Option<&ServerEntry> {
        self.servers.iter().find(|e| e.server.id == id)
    }

    pub fn entry_mut(&mut self, id: ServerId) -> Option<&mut ServerEntry> {
        self.servers.iter_mut().find(|e| e.server.id == id)
    }

    pub fn selected_entry(&self) -> Option<&ServerEntry> {
        self.selected.and_then(|id| self.entry(id))
    }

    /// Rebuilds, once, what the events applied changed in place: see [`TreeState::settle`].
    pub fn settle(&mut self) {
        for t in self.servers.iter_mut().filter_map(|e| e.tree.as_mut()) {
            t.settle();
        }
    }

    /// Removes a server entry, its tree and traffic with it.
    pub fn remove(&mut self, id: ServerId) -> Option<ServerEntry> {
        let i = self.servers.iter().position(|e| e.server.id == id)?;
        Some(self.servers.remove(i))
    }

    /// Adds a manual server, or returns the existing manual entry for the same `host:port`.
    pub fn add_manual(&mut self, server: DiscoveredServer) -> ServerId {
        let key = host_port(&server);
        if let Some(e) = self
            .servers
            .iter()
            .find(|e| e.server.origin == Origin::Manual && e.key().eq_ignore_ascii_case(&key))
        {
            return e.server.id;
        }
        let id = server.id;
        self.servers.push(ServerEntry::new(server));
        id
    }

    pub fn apply(&mut self, event: Event) {
        match event {
            Event::LocalNetwork(state) => {
                // What was heard wins over what was asked: once the network has answered, a
                // later report about this machine's own sends cannot take that back.
                if self.local_network != LocalNetwork::Heard {
                    self.local_network = match state {
                        oscq_core::LocalNetwork::Refused { reason } => {
                            LocalNetwork::Refused(reason)
                        }
                        oscq_core::LocalNetwork::Asked => LocalNetwork::Asked,
                        oscq_core::LocalNetwork::Unanswered => LocalNetwork::Unanswered,
                        oscq_core::LocalNetwork::Heard => LocalNetwork::Heard,
                    };
                }
            }
            Event::ServerFound(s) | Event::ServerChanged(s) | Event::ServerStale(s) => {
                match self.entry_mut(s.id) {
                    Some(e) => e.server = s,
                    None => self.servers.push(ServerEntry::new(s)),
                }
            }
            Event::HostInfo {
                server_id,
                info,
                destination,
                diagnostics,
            } => {
                if let Some(e) = self.entry_mut(server_id) {
                    e.host_info = Some(info);
                    e.destination = Some(destination);
                    e.host_info_error = None;
                    e.host_info_diagnostics = diagnostics;
                    // What a server no longer declares, it no longer publishes.
                    if !e.publishes_peers() {
                        e.peers = PeersState::default();
                    }
                }
            }
            Event::HostInfoUnavailable { server_id, reason } => {
                if let Some(e) = self.entry_mut(server_id) {
                    e.host_info = None;
                    e.destination = None;
                    e.host_info_error = Some(reason);
                    e.host_info_diagnostics.clear();
                    e.peers = PeersState::default();
                }
            }
            Event::Peers {
                server_id,
                at,
                result,
            } => {
                if let Some(e) = self.entry_mut(server_id) {
                    e.peers.asked = false;
                    // PRD 9.10: nothing is shown of the peers of a server that does not
                    // declare them, an answer that arrives all the same included.
                    if !e.publishes_peers() {
                        return;
                    }
                    match result {
                        Ok(reading) => {
                            let mut peers = reading.peers;
                            for c in &mut peers.clients {
                                if let Some(l) = c.listen.as_mut() {
                                    l.sort_unstable();
                                    l.dedup();
                                }
                            }
                            let wall = SystemTime::now()
                                .checked_sub(at.elapsed())
                                .unwrap_or_else(SystemTime::now);
                            e.peers.snapshot = Some(PeersSnapshot {
                                at,
                                wall,
                                peers,
                                this_client: reading.this_client,
                            });
                            e.peers.failure = None;
                        }
                        Err(reason) => e.peers.failure = Some(reason),
                    }
                }
            }
            Event::TreeLoaded {
                server_id,
                raw,
                report,
            } => {
                if let Some(e) = self.entry_mut(server_id) {
                    let value_supported = e.value_supported();
                    let previous = e.tree.take();
                    let version = previous.as_ref().map_or(0, |t| t.version + 1);
                    let (expanded, mut pending) = previous
                        .map(|t| (t.expanded, t.pending))
                        .unwrap_or_default();
                    pending.retain(|p, _| !settled(&report.root, p, value_supported));
                    let mut t = TreeState {
                        root: report.root,
                        raw,
                        diagnostics: report.diagnostics,
                        expanded,
                        pending,
                        version,
                        ..TreeState::default()
                    };
                    t.reindex();
                    e.tree = Some(t);
                }
            }
            Event::SubtreeLoaded {
                server_id,
                path,
                raw,
                report,
            } => {
                if let Some(e) = self.entry_mut(server_id)
                    && let value_supported = e.value_supported()
                    && let Some(t) = e.tree.as_mut()
                {
                    // A node held here is replaced. One the server added since is put in under
                    // its parent: a PATH_ADDED reads that node alone. One whose parent this
                    // tree does not hold has nowhere to go.
                    match t.node_mut(&path) {
                        Some(node) => *node = report.root,
                        None => {
                            if t.root.insert(&path, report.root).is_err() {
                                return;
                            }
                        }
                    }
                    let since = t.renames.len();
                    t.raw_subtrees
                        .insert(path.clone(), RawBody { text: raw, since });
                    t.fetched.insert(path.clone());
                    let prefix = if path == "/" {
                        "/".to_owned()
                    } else {
                        format!("{path}/")
                    };
                    let root = &t.root;
                    t.pending.retain(|p, _| {
                        (*p != path && !p.starts_with(&prefix))
                            || !settled(root, p, value_supported)
                    });
                    t.unavailable
                        .retain(|p| *p != path && !p.starts_with(&prefix));
                    t.version += 1;
                    t.unsettled = true;
                }
            }
            Event::ValueChanged {
                server_id,
                path,
                value,
            } => {
                if let Some(t) = self.entry_mut(server_id).and_then(|e| e.tree.as_mut()) {
                    match value {
                        AttributeReply::Value(v) => {
                            if let Some(node) = t.node_mut(&path) {
                                node.value = Some(parse_value(v));
                                t.pending.remove(&path);
                                t.unavailable.remove(&path);
                            }
                        }
                        // No value read: what the user sent stays shown, unconfirmed.
                        AttributeReply::Unsupported | AttributeReply::NoContent => {
                            t.unavailable.insert(path);
                        }
                    }
                }
            }
            Event::TransportState { server_id, state } => {
                if let Some(e) = self.entry_mut(server_id) {
                    match state {
                        TransportState::Connecting => e.conn = ConnState::Connecting,
                        TransportState::HttpOnly => e.conn = ConnState::Connected,
                        TransportState::WebSocketOpen => e.ws = WsState::Open,
                        TransportState::WebSocketLive => e.ws = WsState::Live,
                        TransportState::WebSocketLost { retry_in, reason } => {
                            e.ws = WsState::Lost { retry_in, reason }
                        }
                        TransportState::Disconnected => e.conn = ConnState::Disconnected,
                        TransportState::Failed(r) => e.conn = ConnState::Failed(r),
                    }
                    // A new or closed connection starts with no WebSocket and no listens, and
                    // with no reading on its way: an answer to the old one is dropped.
                    if !matches!(e.conn, ConnState::Connected) {
                        e.ws = WsState::Absent;
                        e.listening.clear();
                        e.peers.asked = false;
                    }
                }
            }
            // The node added arrives on its own, read alone, as a subtree at its path.
            Event::PathAdded { .. } => {}
            Event::PathRemoved { server_id, path } => {
                if let Some(e) = self.entry_mut(server_id) {
                    e.listening.retain(|p| !is_within(p, &path));
                    if let Some(t) = e.tree.as_mut() {
                        t.pending.retain(|p, _| !is_within(p, &path));
                        t.unavailable.retain(|p| !is_within(p, &path));
                        t.expanded.retain(|p| !is_within(p, &path));
                        t.fetched.retain(|p| !is_within(p, &path));
                        t.raw_subtrees.retain(|p, _| !is_within(p, &path));
                        // The node leaves the tree where it is: nothing is read.
                        if t.root.remove(&path).is_some() {
                            t.version += 1;
                            t.unsettled = true;
                        }
                    }
                }
            }
            Event::PathRenamed {
                server_id,
                old,
                new,
            } => {
                let Some(e) = self.entry_mut(server_id) else {
                    return;
                };
                let set = |s: &mut HashSet<String>| {
                    *s = s
                        .drain()
                        .map(|p| renamed(&p, &old, &new).unwrap_or(p))
                        .collect();
                };
                set(&mut e.listening);
                let Some(t) = e.tree.as_mut() else {
                    return;
                };
                set(&mut t.unavailable);
                set(&mut t.expanded);
                set(&mut t.fetched);
                t.pending = t
                    .pending
                    .drain()
                    .map(|(p, v)| (renamed(&p, &old, &new).unwrap_or(p), v))
                    .collect();
                t.raw_subtrees = t
                    .raw_subtrees
                    .drain()
                    .map(|(p, b)| (renamed(&p, &old, &new).unwrap_or(p), b))
                    .collect();
                // The node moves where it is, its values with it: nothing is read.
                let outcome = t.root.rename(&old, &new);
                let read = match outcome {
                    Renamed::Invalid => return,
                    Renamed::Moved | Renamed::UnknownParent => None,
                    // A server renames only to a free name: this tree had parted from the
                    // server's, and the parent, read once, puts it right.
                    Renamed::Replaced => Some(parent_path(&new)),
                    // Nothing here moved. What the server holds at the new path is read alone,
                    // as an addition, unless its parent was never loaded here: there is then
                    // nothing to show it in.
                    Renamed::UnknownOld => t.root.at(&parent_path(&new)).map(|_| new.clone()),
                };
                if matches!(outcome, Renamed::Moved | Renamed::Replaced) {
                    t.renames.push((old, new));
                }
                t.version += 1;
                t.unsettled = true;
                if let Some(path) = read {
                    self.reads.push((server_id, path));
                }
            }
            Event::TrafficLogged(r) => {
                if let Some(e) = self.entry_mut(r.server_id) {
                    e.traffic.push(r);
                }
            }
            Event::Error { server_id, error } => {
                match server_id.and_then(|id| self.entry_mut(id)) {
                    Some(e) => e.last_error = Some(error),
                    None => {
                        self.global_error = Some(match &error.path {
                            Some(p) => format!("{p}: {}", error.message),
                            None => error.message,
                        })
                    }
                }
            }
            // PRD 9.6: an error the same operation has since overcome is no longer shown.
            Event::Succeeded {
                server_id,
                operation,
                path,
            } => {
                if let Some(e) = self.entry_mut(server_id)
                    && e.last_error.as_ref().is_some_and(|err| {
                        err.operation == operation && (path.is_none() || err.path == path)
                    })
                {
                    e.last_error = None;
                }
            }
        }
    }
}

/// Documents of numbered tracks, for the tests of renames: `/tracks/1` to `/tracks/n`, each
/// carrying the identity of the track it holds in a value below it, so that a track moved to
/// the wrong place shows.
#[cfg(test)]
pub(crate) mod tracks {
    /// The body of track `id` at `/tracks/{n}`.
    pub fn track(n: usize, id: usize) -> String {
        format!(
            r#"{{"FULL_PATH":"/tracks/{n}","CONTENTS":{{"id":{{"FULL_PATH":"/tracks/{n}/id","TYPE":"i","ACCESS":3,"VALUE":[{id}]}}}}}}"#
        )
    }

    /// The body of `/tracks` holding the tracks `ids` in that order.
    pub fn body(ids: &[usize]) -> String {
        let tracks: Vec<String> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| format!(r#""{}":{}"#, i + 1, track(i + 1, *id)))
            .collect();
        format!(
            r#"{{"FULL_PATH":"/tracks","CONTENTS":{{{}}}}}"#,
            tracks.join(",")
        )
    }

    /// The root document holding [`body`].
    pub fn doc(ids: &[usize]) -> String {
        format!(
            r#"{{"FULL_PATH":"/","CONTENTS":{{"tracks":{}}}}}"#,
            body(ids)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oscq_core::{ServiceKind, parse_document};
    use serde_json::json;

    /// PRD 9.10: an answer about the peers of a server that does not declare them is not kept,
    /// even one that arrives: had it been, the server declaring them later would show, as its
    /// own, a reading made before it published anything.
    #[test]
    fn an_answer_from_a_server_that_does_not_declare_peers_is_not_kept() {
        let mut st = AppState::default();
        let s = server();
        let id = s.id;
        st.apply(Event::ServerFound(s));
        st.apply(Event::TransportState {
            server_id: id,
            state: TransportState::HttpOnly,
        });
        let host_info = |json: &str| {
            let (info, diagnostics) = HostInfo::parse(json.as_bytes()).unwrap();
            let destination = info.osc_destination("studio.local", 2345);
            Event::HostInfo {
                server_id: id,
                info,
                destination,
                diagnostics,
            }
        };
        let answer = || {
            let (peers, _) = oscq_core::Peers::parse(
                br#"{"CLIENTS":[{"IP":"10.0.0.9","PORT":1,"LISTEN":["/a"]}]}"#,
            )
            .unwrap();
            Event::Peers {
                server_id: id,
                at: Instant::now(),
                result: Ok(oscq_core::PeersReading {
                    peers,
                    this_client: None,
                }),
            }
        };
        st.apply(host_info(r#"{"EXTENSIONS":{}}"#));
        st.apply(answer());
        let e = st.entry(id).unwrap();
        assert_eq!(e.peers.snapshot, None, "not kept");
        assert_eq!(e.peers_view(), PeersView::NotPublished);
        st.apply(host_info(r#"{"EXTENSIONS":{"PEERS":true}}"#));
        assert_eq!(
            st.entry(id).unwrap().peers_view(),
            PeersView::NotRead,
            "declared now, and nothing read since"
        );
        st.apply(answer());
        assert!(matches!(
            st.entry(id).unwrap().peers_view(),
            PeersView::Read { .. }
        ));
        // Declared no more: what it published before is not shown, nor kept.
        st.apply(host_info(r#"{"EXTENSIONS":{"PEERS":false}}"#));
        let e = st.entry(id).unwrap();
        assert_eq!(e.peers_view(), PeersView::NotPublished);
        assert_eq!(e.peers.snapshot, None);
    }

    /// The reasons the client gives for a failed `?PEERS`, each without its address.
    #[test]
    fn a_short_reason_drops_the_address_and_keeps_the_rest() {
        let url = "http://10.0.0.2:5000/?PEERS";
        for (reason, short) in [
            (format!("{url} answered HTTP 500"), "answered HTTP 500"),
            (
                format!("{url} answered 204 with no document"),
                "answered 204 with no document",
            ),
            (
                format!("could not connect to {url}: tcp connect error: Connection refused"),
                "could not connect: tcp connect error: Connection refused",
            ),
            (
                format!("no answer from {url} within the timeout"),
                "no answer within the timeout",
            ),
            (
                format!("invalid PEERS reply from {url}: CLIENTS is not a list"),
                "invalid PEERS reply: CLIENTS is not a list",
            ),
            (
                format!("response from {url} is larger than 9 bytes"),
                "response is larger than 9 bytes",
            ),
            ("not connected".to_owned(), "not connected"),
            (url.to_owned(), url),
        ] {
            assert_eq!(short_reason(&reason), short, "{reason}");
        }
    }

    fn server() -> DiscoveredServer {
        DiscoveredServer {
            id: ServerId::next(),
            kind: ServiceKind::OscQuery,
            name: "OSCQuery Helper".into(),
            host: "studio.local".into(),
            port: 2345,
            addresses: Vec::new(),
            origin: Origin::Mdns {
                instance: "OSCQuery Helper".into(),
                service_type: "_oscjson._tcp.local.".into(),
            },
            stale: false,
        }
    }

    /// PRD 9.6: an error is cleared by the success of the operation it comes from, on the same
    /// path, and by nothing else.
    #[test]
    fn an_error_is_cleared_only_by_the_same_operation_succeeding() {
        use oscq_core::{Operation, UserFacingError};
        let mut s = AppState::default();
        let srv = server();
        let id = srv.id;
        s.apply(Event::ServerFound(srv));
        let fail = |s: &mut AppState, operation, path: Option<&str>| {
            s.apply(Event::Error {
                server_id: Some(id),
                error: UserFacingError {
                    operation,
                    path: path.map(str::to_owned),
                    message: "failed".into(),
                },
            });
        };
        let succeed = |s: &mut AppState, operation, path: Option<&str>| {
            s.apply(Event::Succeeded {
                server_id: id,
                operation,
                path: path.map(str::to_owned),
            });
        };
        let shown = |s: &AppState| s.entry(id).unwrap().last_error.is_some();
        fail(&mut s, Operation::Connect, Some("/"));
        succeed(&mut s, Operation::LoadTree, Some("/"));
        succeed(&mut s, Operation::ReadValue, None);
        assert!(
            shown(&s),
            "another operation does not clear a connection error"
        );
        succeed(&mut s, Operation::Connect, None);
        assert!(
            !shown(&s),
            "a connection that succeeds clears the failed one"
        );

        for op in [Operation::LoadTree, Operation::ReadValue, Operation::Send] {
            fail(&mut s, op, Some("/a/x"));
            succeed(&mut s, op, Some("/b"));
            assert!(shown(&s), "{op:?} on another path does not clear it");
            for other in [Operation::LoadTree, Operation::ReadValue, Operation::Send] {
                if other != op {
                    succeed(&mut s, other, Some("/a/x"));
                }
            }
            assert!(
                shown(&s),
                "another operation on the path does not clear {op:?}"
            );
            succeed(&mut s, op, Some("/a/x"));
            assert!(!shown(&s), "{op:?} succeeding on the path clears it");
        }
    }

    fn loaded(s: &mut AppState, id: ServerId) {
        let raw = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","CONTENTS":{"x":{"FULL_PATH":"/a/x","TYPE":"f","VALUE":[0.1]}}},"b":{"FULL_PATH":"/b","TYPE":"i"}}}"#;
        s.apply(Event::TreeLoaded {
            server_id: id,
            raw: Arc::from(raw),
            report: parse_document(raw.as_bytes()).unwrap(),
        });
    }

    #[test]
    fn found_changed_stale_update_one_entry() {
        let mut st = AppState::default();
        let mut s = server();
        st.apply(Event::ServerFound(s.clone()));
        s.stale = true;
        st.apply(Event::ServerStale(s.clone()));
        assert_eq!(st.servers.len(), 1);
        assert!(st.servers[0].server.stale);
        s.stale = false;
        st.apply(Event::ServerChanged(s));
        assert!(!st.servers[0].server.stale);
    }

    #[test]
    fn tree_values_pending_and_subtrees() {
        let mut st = AppState::default();
        let s = server();
        let id = s.id;
        st.apply(Event::ServerFound(s));
        loaded(&mut st, id);
        let t = st.entry_mut(id).unwrap().tree.as_mut().unwrap();
        t.expanded.insert("/a".into());
        t.pending.insert("/a/x".into(), vec![OscType::Float(0.9)]);

        st.apply(Event::ValueChanged {
            server_id: id,
            path: "/a/x".into(),
            value: AttributeReply::Value(json!([0.9])),
        });
        let t = st.entry(id).unwrap().tree.as_ref().unwrap();
        assert!(t.pending.is_empty(), "confirmed by the server");
        let x = t.root.find("/a/x").unwrap();
        assert_eq!(crate::widget::value_f64(x.value.as_ref(), 0), Some(0.9));

        st.apply(Event::ValueChanged {
            server_id: id,
            path: "/b".into(),
            value: AttributeReply::NoContent,
        });
        assert!(
            st.entry(id)
                .unwrap()
                .tree
                .as_ref()
                .unwrap()
                .unavailable
                .contains("/b")
        );

        let sub = r#"{"FULL_PATH":"/a","CONTENTS":{"y":{"FULL_PATH":"/a/y","TYPE":"s"}}}"#;
        st.apply(Event::SubtreeLoaded {
            server_id: id,
            path: "/a".into(),
            raw: Arc::from(sub),
            report: parse_document(sub.as_bytes()).unwrap(),
        });
        let t = st.entry(id).unwrap().tree.as_ref().unwrap();
        assert!(t.root.find("/a/y").is_some() && t.root.find("/a/x").is_none());
        assert_eq!(t.raw_subtrees.get("/a").map(|r| &*r.text), Some(sub));
        assert!(t.fetched.contains("/a"));
        assert!(t.expanded.contains("/a"), "expansion kept");

        loaded(&mut st, id);
        assert!(
            st.entry(id)
                .unwrap()
                .tree
                .as_ref()
                .unwrap()
                .expanded
                .contains("/a"),
            "expansion kept across reload"
        );
    }

    #[test]
    fn a_reload_replaces_a_sent_value_only_with_a_value_read() {
        let mut st = AppState::default();
        let s = server();
        let id = s.id;
        st.apply(Event::ServerFound(s));
        loaded(&mut st, id);
        let t = st.entry_mut(id).unwrap().tree.as_mut().unwrap();
        for p in ["/w", "/r", "/r_none", "/gone"] {
            t.pending.insert(p.into(), vec![OscType::Int(7)]);
        }
        let raw = r#"{"FULL_PATH":"/","CONTENTS":{
            "w":{"FULL_PATH":"/w","TYPE":"i","ACCESS":2,"VALUE":[1]},
            "r":{"FULL_PATH":"/r","TYPE":"i","ACCESS":3,"VALUE":[1]},
            "r_none":{"FULL_PATH":"/r_none","TYPE":"i","ACCESS":3}}}"#;
        st.apply(Event::TreeLoaded {
            server_id: id,
            raw: Arc::from(raw),
            report: parse_document(raw.as_bytes()).unwrap(),
        });
        let t = st.entry(id).unwrap().tree.as_ref().unwrap();
        let mut kept: Vec<&str> = t.pending.keys().map(String::as_str).collect();
        kept.sort_unstable();
        assert_eq!(kept, ["/r_none", "/w"]);

        for value in [AttributeReply::Unsupported, AttributeReply::NoContent] {
            st.apply(Event::ValueChanged {
                server_id: id,
                path: "/w".into(),
                value,
            });
        }
        let t = st.entry(id).unwrap().tree.as_ref().unwrap();
        assert!(t.pending.contains_key("/w"), "no value read, still shown");
        assert!(t.unavailable.contains("/w"));
    }

    #[test]
    fn renames_and_removals_move_local_state() {
        let mut st = AppState::default();
        let s = server();
        let id = s.id;
        st.apply(Event::ServerFound(s));
        loaded(&mut st, id);
        st.apply(Event::TransportState {
            server_id: id,
            state: TransportState::HttpOnly,
        });
        let e = st.entry_mut(id).unwrap();
        e.listening.extend(["/a/x".to_owned(), "/b".to_owned()]);
        let t = e.tree.as_mut().unwrap();
        t.expanded.insert("/a".into());
        t.pending.insert("/a/x".into(), vec![OscType::Float(0.3)]);

        st.apply(Event::PathRenamed {
            server_id: id,
            old: "/a".into(),
            new: "/c".into(),
        });
        let e = st.entry(id).unwrap();
        let t = e.tree.as_ref().unwrap();
        assert!(e.listening.contains("/c/x") && !e.listening.contains("/a/x"));
        assert!(e.listening.contains("/b"));
        assert!(t.expanded.contains("/c") && !t.expanded.contains("/a"));
        assert_eq!(t.pending.get("/c/x"), Some(&vec![OscType::Float(0.3)]));
        // The node moved in the tree, found by its new path before the index is rebuilt.
        assert!(t.node("/c/x").is_some() && t.node("/a").is_none());
        assert_eq!(t.node("/c/x").unwrap().full_path, "/c/x");
        assert_eq!(t.renames, [("/a".to_owned(), "/c".to_owned())]);
        assert!(st.reads.is_empty(), "nothing read: {:?}", st.reads);
        st.settle();
        let t = st.entry(id).unwrap().tree.as_ref().unwrap();
        assert!(t.paths.contains_key("/c/x"));
        assert!(!t.paths.contains_key("/a/x"));

        st.apply(Event::PathRemoved {
            server_id: id,
            path: "/c".into(),
        });
        let e = st.entry(id).unwrap();
        let t = e.tree.as_ref().unwrap();
        assert_eq!(e.listening.iter().collect::<Vec<_>>(), [&"/b".to_owned()]);
        assert!(t.pending.is_empty() && t.expanded.is_empty());
        assert!(t.node("/c").is_none(), "removed in place");
        assert!(t.node("/b").is_some());
        assert!(st.reads.is_empty(), "nothing read: {:?}", st.reads);

        st.apply(Event::TransportState {
            server_id: id,
            state: TransportState::WebSocketLive,
        });
        assert_eq!(st.entry(id).unwrap().ws, WsState::Live);
        st.apply(Event::TransportState {
            server_id: id,
            state: TransportState::Disconnected,
        });
        let e = st.entry(id).unwrap();
        assert_eq!(e.ws, WsState::Absent);
        assert!(e.listening.is_empty());
    }

    /// A track inserted at the second place of 2 240, then removed, as the REAPER server of
    /// PRISM announces them: 4 478 renames, which OSCQuery Inspector 0.7.0 answered by reading
    /// the whole of `/tracks` for each. Applied in place, the tree is the one a full read gives,
    /// its index too, and not one read is asked; the node added is read alone, by the service.
    #[test]
    fn a_cascade_applied_in_place_is_a_full_read_and_reads_nothing() {
        const N: usize = 2240;
        let mut st = AppState::default();
        let s = server();
        let id = s.id;
        st.apply(Event::ServerFound(s));
        let ids: Vec<usize> = (1..=N).collect();
        let raw = tracks::doc(&ids);
        st.apply(Event::TreeLoaded {
            server_id: id,
            raw: Arc::from(raw.as_str()),
            report: parse_document(raw.as_bytes()).unwrap(),
        });
        let rename = |st: &mut AppState, old: usize, new: usize| {
            st.apply(Event::PathRenamed {
                server_id: id,
                old: format!("/tracks/{old}"),
                new: format!("/tracks/{new}"),
            });
        };
        let full = |ids: &[usize]| parse_document(tracks::doc(ids).as_bytes()).unwrap().root;
        let id_at = |st: &AppState, n: usize| {
            let t = st.entry(id).unwrap().tree.as_ref().unwrap();
            let node = t.node(&format!("/tracks/{n}/id"));
            crate::widget::value_f64(node.and_then(|n| n.value.as_ref()), 0)
        };

        for k in (2..=N).rev() {
            rename(&mut st, k, k + 1);
        }
        let added = tracks::track(2, 0);
        st.apply(Event::SubtreeLoaded {
            server_id: id,
            path: "/tracks/2".into(),
            raw: Arc::from(added.as_str()),
            report: parse_document(added.as_bytes()).unwrap(),
        });
        st.settle();
        let mut inserted = ids.clone();
        inserted.insert(1, 0);
        let t = st.entry(id).unwrap().tree.as_ref().unwrap();
        assert!(t.root == full(&inserted), "inserted: not a full read");
        assert!(t.paths == tree::index_paths(&t.root), "index rebuilt");
        assert_eq!(t.nodes, t.root.count());
        assert_eq!(id_at(&st, 2), Some(0.0));
        assert_eq!(id_at(&st, N + 1), Some(N as f64));

        st.apply(Event::PathRemoved {
            server_id: id,
            path: "/tracks/2".into(),
        });
        for k in 3..=N + 1 {
            rename(&mut st, k, k - 1);
        }
        st.settle();
        let t = st.entry(id).unwrap().tree.as_ref().unwrap();
        assert!(t.root == full(&ids), "removed: not a full read");
        assert!(t.paths == tree::index_paths(&t.root), "index rebuilt");
        assert_eq!(t.renames.len(), 2 * (N - 1));
        assert!(st.reads.is_empty(), "{:?}", st.reads);
    }

    /// What a rename cannot apply alone is read once, and only that: the new path of a node
    /// this tree did not hold, or the parent of a node a rename found still here, which says
    /// this tree had parted from the server's. A node renamed out of this tree leaves it, and
    /// nothing is read.
    #[test]
    fn a_rename_this_tree_cannot_apply_alone_reads_the_least() {
        let mut st = AppState::default();
        let s = server();
        let id = s.id;
        st.apply(Event::ServerFound(s));
        loaded(&mut st, id);
        let rename = |st: &mut AppState, old: &str, new: &str| {
            st.apply(Event::PathRenamed {
                server_id: id,
                old: old.into(),
                new: new.into(),
            });
            std::mem::take(&mut st.reads)
        };
        // The new path alone, its parent being held.
        let read = rename(&mut st, "/nowhere", "/a/q");
        assert_eq!(read, [(id, "/a/q".to_owned())]);
        // Nothing: no parent to show it in.
        assert!(rename(&mut st, "/nowhere", "/zz/q").is_empty());
        // Onto a node still held: the parent, once.
        assert_eq!(rename(&mut st, "/b", "/a/x"), [(id, "/a".to_owned())]);
        // Out of this tree, and into itself: nothing.
        assert!(rename(&mut st, "/a/x", "/zz/x").is_empty());
        assert!(rename(&mut st, "/a", "/a/in").is_empty());
        st.settle();
        let t = st.entry(id).unwrap().tree.as_ref().unwrap();
        assert!(t.node("/a").is_some() && t.node("/a/x").is_none() && t.node("/b").is_none());
        // Only the renames that moved a node here are kept, for the bodies received before.
        assert_eq!(t.renames, [("/b".to_owned(), "/a/x".to_owned())]);
    }

    #[test]
    fn send_blocked_reasons() {
        let mut st = AppState::default();
        let s = server();
        let id = s.id;
        st.apply(Event::ServerFound(s));
        assert_eq!(
            st.entry(id).unwrap().send_blocked().unwrap(),
            "not connected"
        );
        st.apply(Event::TransportState {
            server_id: id,
            state: TransportState::HttpOnly,
        });
        assert!(
            st.entry(id)
                .unwrap()
                .send_blocked()
                .unwrap()
                .contains("not received")
        );
        st.apply(Event::HostInfoUnavailable {
            server_id: id,
            reason: "404".into(),
        });
        assert!(
            st.entry(id)
                .unwrap()
                .send_blocked()
                .unwrap()
                .contains("404")
        );
        let (info, diagnostics) =
            HostInfo::parse(br#"{"OSC_PORT":1240,"OSC_TRANSPORT":"TCP"}"#).unwrap();
        let destination = info.osc_destination("studio.local", 2345);
        st.apply(Event::HostInfo {
            server_id: id,
            info,
            destination,
            diagnostics,
        });
        assert!(
            st.entry(id)
                .unwrap()
                .send_blocked()
                .unwrap()
                .contains("TCP")
        );
        st.apply(Event::TransportState {
            server_id: id,
            state: TransportState::Failed("refused".into()),
        });
        assert_eq!(
            st.entry(id).unwrap().send_blocked().unwrap(),
            "not connected: refused"
        );
    }

    #[test]
    fn manual_entries_are_not_duplicated() {
        let mut st = AppState::default();
        let mut a = server();
        a.origin = Origin::Manual;
        let mut b = a.clone();
        b.id = ServerId::next();
        b.host = "STUDIO.local".into();
        let ia = st.add_manual(a);
        let ib = st.add_manual(b);
        assert_eq!(ia, ib);
        assert_eq!(st.servers.len(), 1);
    }
}
