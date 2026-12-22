//! OSCQuery protocol client: address space types, HTTP client, WebSocket client and OSC sending.
//!
//! Must never depend on `egui` or `eframe`.

pub mod client;
pub mod document;
pub mod host_info;
pub mod model;
pub mod osc;
pub mod path;
pub mod peers;
pub mod server;
pub mod service;
pub mod types;
pub mod ws;

pub use client::{
    AttributeReply, ClientConfig, ClientError, DEFAULT_MAX_BODY, Document, OscQueryClient,
};
pub use document::{Diagnostic, DiagnosticKind, DocumentError, ParseReport, parse_document};
pub use host_info::{HostInfo, OscDestination, OscTransport, PortSource, SendBlocked};
pub use model::{Access, ArgEntry, ClipMode, Node, PerArg, Range, Renamed};
pub use osc::{CoerceError, OscError, OscUdpSender};
pub use path::{OscPath, PathError};
pub use peers::{PeerClient, PeerSender, Peers, PeersError, PeersReading};
pub use server::{
    AddressClass, DiscoveredServer, InterfaceRef, Origin, ServerAddress, ServerId, ServiceKind,
};
pub use service::{
    BlockMessage, Command, Direction, Event, LocalNetwork, Notify, Operation, TrafficRecord,
    TransportState, UserFacingError,
};
pub use types::{ArgType, TypeError, TypeSignature, TypeTag};
