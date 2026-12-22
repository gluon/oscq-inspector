//! HTTP client for OSCQuery servers: tree, `HOST_INFO` and per attribute queries.

use std::net::SocketAddr;
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::Value;
use tokio::time::timeout;
use url::Url;

use crate::document::{Diagnostic, DocumentError, ParseReport, parse_document, parse_json};
use crate::host_info::HostInfo;
use crate::peers::{MAX_PEERS_BODY, Peers, PeersError};

/// A document above this size is refused, unless [`ClientConfig::max_body`] says otherwise. The
/// default of libossia's client.
pub const DEFAULT_MAX_BODY: usize = 1024 * 1024 * 1024;

/// The reply to a query, `HOST_INFO` or one attribute of one node, is refused above this size
/// whatever [`ClientConfig::max_body`] allows a document: neither grows with the tree.
pub const MAX_QUERY_BODY: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub connect_timeout: Duration,
    /// How long a server may stay silent: before it starts to answer a query, and between two
    /// pieces of any body. Never the whole of a body, which takes the time its size takes.
    pub silence_timeout: Duration,
    /// How long a server may take to start answering with a document, a node and everything
    /// below it: some build the whole of it before they send its first byte.
    pub document_timeout: Duration,
    /// The largest document read, in bytes. A smaller one bounds the replies to queries too.
    pub max_body: usize,
    /// Names resolved to these addresses, tried in this order, instead of by the system resolver.
    /// Empty in use; a test sets it to stand for a resolver that answers IPv6 first.
    pub resolve: Vec<(String, Vec<SocketAddr>)>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(3),
            silence_timeout: Duration::from_secs(10),
            document_timeout: Duration::from_secs(60),
            max_body: DEFAULT_MAX_BODY,
            resolve: Vec::new(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("not an http URL with a host and port: {0}")]
    InvalidBaseUrl(String),
    #[error("OSC path {0:?} cannot be put in a URL")]
    InvalidPath(String),
    #[error("could not connect to {url}: {}", with_causes(.source))]
    Connect { url: String, source: reqwest::Error },
    #[error("no answer from {url} within the timeout")]
    Timeout { url: String },
    #[error("{url} answered HTTP {status}")]
    Status { url: String, status: u16 },
    #[error("{url} answered 204 with no document")]
    NoDocument { url: String },
    #[error("response from {url} is larger than {limit} bytes")]
    BodyTooLarge { url: String, limit: usize },
    #[error("request to {url} failed: {}", with_causes(.source))]
    Transport { url: String, source: reqwest::Error },
    #[error("invalid response from {url}: {source}")]
    Document { url: String, source: DocumentError },
    #[error("invalid PEERS reply from {url}: {source}")]
    Peers { url: String, source: PeersError },
    #[error("could not build the HTTP client: {0}")]
    Build(reqwest::Error),
}

impl ClientError {
    /// The server was not reached, or stopped answering: nothing it declared has changed.
    pub fn is_unreachable(&self) -> bool {
        matches!(
            self,
            ClientError::Connect { .. }
                | ClientError::Timeout { .. }
                | ClientError::Transport { .. }
        )
    }
}

/// An error followed by its causes. reqwest names only the step that failed, "error sending
/// request"; the reason, a refused connection or a missing route, is in its sources.
fn with_causes(e: &(dyn std::error::Error + 'static)) -> String {
    let mut text = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        let c_text = c.to_string();
        if !text.ends_with(&c_text) {
            text.push_str(": ");
            text.push_str(&c_text);
        }
        cause = c.source();
    }
    text
}

/// A failure at the connection level, whatever step reqwest says it was in when it surfaced.
/// A connection kept in the pool and reused after the server has gone is reset while the
/// request is being sent, which reqwest reports as a send failure and Windows as
/// `os error 10054`; the same server on Linux or macOS has usually closed the socket already,
/// so a new connection is opened, refused, and reported as a connect failure. One thing
/// happened, the server was not reached, and the window says so in one way (PRD 9.6,
/// CLAUDE.md law 1) instead of leaking which step reqwest was in.
fn is_connection_level(e: &(dyn std::error::Error + 'static)) -> bool {
    use std::io::ErrorKind::{
        BrokenPipe, ConnectionAborted, ConnectionRefused, ConnectionReset, HostUnreachable,
        NetworkDown, NetworkUnreachable, NotConnected,
    };
    let mut cause = Some(e);
    while let Some(c) = cause {
        if let Some(io) = c.downcast_ref::<std::io::Error>()
            && matches!(
                io.kind(),
                ConnectionReset
                    | ConnectionRefused
                    | ConnectionAborted
                    | NotConnected
                    | BrokenPipe
                    | HostUnreachable
                    | NetworkUnreachable
                    | NetworkDown
            )
        {
            return true;
        }
        cause = c.source();
    }
    false
}

/// A fetched address space document: the body exactly as received, and its parsed model.
#[derive(Debug, Clone)]
pub struct Document {
    pub raw: String,
    pub report: ParseReport,
}

/// The reply to a single attribute query, `/path?ATTR`.
#[derive(Debug, Clone, PartialEq)]
pub enum AttributeReply {
    /// 200 with the attribute: the value stored under the attribute key.
    Value(Value),
    /// 200 with an empty object: the attribute is unsupported or absent for that node.
    Unsupported,
    /// 204: valid request, no content, for example `VALUE` on a node that is not readable.
    NoContent,
}

#[derive(Debug, Clone)]
pub struct OscQueryClient {
    http: reqwest::Client,
    base: Url,
    host: String,
    port: u16,
    config: ClientConfig,
}

impl OscQueryClient {
    pub fn new(base: Url) -> Result<Self, ClientError> {
        Self::with_config(base, ClientConfig::default())
    }

    /// `base` is the server's HTTP address, `http://host:port`. Any path on it is ignored.
    pub fn with_config(base: Url, config: ClientConfig) -> Result<Self, ClientError> {
        if base.scheme() != "http" {
            return Err(ClientError::InvalidBaseUrl(base.to_string()));
        }
        let host = match base.host() {
            Some(url::Host::Ipv6(a)) => a.to_string(),
            Some(h) => h.to_string(),
            None => return Err(ClientError::InvalidBaseUrl(base.to_string())),
        };
        let port = base
            .port_or_known_default()
            .ok_or_else(|| ClientError::InvalidBaseUrl(base.to_string()))?;
        // OSCQuery servers are on the LAN: a system proxy would only misroute requests.
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(config.connect_timeout);
        for (name, addrs) in &config.resolve {
            builder = builder.resolve_to_addrs(name, addrs);
        }
        let http = builder.build().map_err(ClientError::Build)?;
        Ok(Self {
            http,
            base,
            host,
            port,
            config,
        })
    }

    pub fn base(&self) -> &Url {
        &self.base
    }

    /// HTTP host, without brackets for IPv6.
    pub fn http_host(&self) -> &str {
        &self.host
    }

    pub fn http_port(&self) -> u16 {
        self.port
    }

    /// The URL for an OSC path and an optional attribute query.
    pub fn url_for(&self, path: &str, attribute: Option<&str>) -> Result<Url, ClientError> {
        let mut url = self.base.clone();
        url.set_fragment(None);
        url.set_path("/");
        if let Some(rest) = path.strip_prefix('/') {
            if !rest.is_empty() {
                let mut segments = url
                    .path_segments_mut()
                    .map_err(|_| ClientError::InvalidPath(path.to_owned()))?;
                segments.clear();
                segments.extend(rest.split('/'));
            }
        } else {
            return Err(ClientError::InvalidPath(path.to_owned()));
        }
        url.set_query(attribute);
        Ok(url)
    }

    /// GET on a path: the node and all its descendants.
    pub async fn fetch_tree(&self, path: &str) -> Result<Document, ClientError> {
        let url = self.url_for(path, None)?;
        let (status, body) = self
            .get_within(&url, self.config.max_body, self.config.document_timeout)
            .await?;
        if status == StatusCode::NO_CONTENT {
            return Err(ClientError::NoDocument {
                url: url.to_string(),
            });
        }
        let report = parse_document(&body).map_err(|source| ClientError::Document {
            url: url.to_string(),
            source,
        })?;
        Ok(Document {
            raw: String::from_utf8_lossy(&body).into_owned(),
            report,
        })
    }

    /// `HOST_INFO` query on the root.
    pub async fn fetch_host_info(&self) -> Result<(HostInfo, Vec<Diagnostic>), ClientError> {
        let url = self.url_for("/", Some("HOST_INFO"))?;
        let (status, body) = self.get(&url).await?;
        if status == StatusCode::NO_CONTENT {
            return Err(ClientError::NoDocument {
                url: url.to_string(),
            });
        }
        HostInfo::parse(&body).map_err(|source| ClientError::Document {
            url: url.to_string(),
            source,
        })
    }

    /// Single attribute query, `/path?ATTR`. 200 and 204 are both success.
    pub async fn fetch_attribute(
        &self,
        path: &str,
        attribute: &str,
    ) -> Result<AttributeReply, ClientError> {
        let url = self.url_for(path, Some(attribute))?;
        let (status, body) = self.get(&url).await?;
        if status == StatusCode::NO_CONTENT || body.iter().all(u8::is_ascii_whitespace) {
            return Ok(AttributeReply::NoContent);
        }
        let doc_err = |source| ClientError::Document {
            url: url.to_string(),
            source,
        };
        let Value::Object(mut obj) = parse_json(&body).map_err(doc_err)? else {
            return Err(doc_err(DocumentError::NotAnObject));
        };
        // A server that ignores the query and returns other keys is treated like an empty object.
        Ok(match obj.remove(attribute) {
            Some(v) => AttributeReply::Value(v),
            None => AttributeReply::Unsupported,
        })
    }

    /// `?PEERS` on the root, the only path it is asked on (PRD 7.6). The caller asks only a server
    /// that declares the extension. A reply with no document, 204 or an empty body, is a failure:
    /// a server that declares its peers and publishes nothing has not answered.
    pub async fn fetch_peers(&self) -> Result<(Peers, Vec<Diagnostic>), ClientError> {
        let url = self.url_for("/", Some(crate::peers::EXT_PEERS))?;
        let limit = self.config.max_body.min(MAX_PEERS_BODY);
        let (status, body) = self
            .get_within(&url, limit, self.config.silence_timeout)
            .await?;
        if status == StatusCode::NO_CONTENT || body.iter().all(u8::is_ascii_whitespace) {
            return Err(ClientError::NoDocument {
                url: url.to_string(),
            });
        }
        Peers::parse(&body).map_err(|source| ClientError::Peers {
            url: url.to_string(),
            source,
        })
    }

    /// GET of a query, with status and size checks. Returns the status, 200 or 204, and the body.
    async fn get(&self, url: &Url) -> Result<(StatusCode, Vec<u8>), ClientError> {
        let limit = self.config.max_body.min(MAX_QUERY_BODY);
        self.get_within(url, limit, self.config.silence_timeout)
            .await
    }

    /// GET refusing a body above `limit` bytes, announced or received. The server has
    /// `answer_within` to start answering, then `silence_timeout` for each piece of the body.
    async fn get_within(
        &self,
        url: &Url,
        limit: usize,
        answer_within: Duration,
    ) -> Result<(StatusCode, Vec<u8>), ClientError> {
        let u = url.to_string();
        let silent = |_| ClientError::Timeout { url: u.clone() };
        let classify = |e: reqwest::Error| {
            // The URL is said once, by this error.
            let e = e.without_url();
            if e.is_timeout() {
                ClientError::Timeout { url: u.clone() }
            } else if e.is_connect() || is_connection_level(&e) {
                ClientError::Connect {
                    url: u.clone(),
                    source: e,
                }
            } else {
                ClientError::Transport {
                    url: u.clone(),
                    source: e,
                }
            }
        };
        let mut resp = timeout(answer_within, self.http.get(url.clone()).send())
            .await
            .map_err(silent)?
            .map_err(classify)?;
        let status = resp.status();
        if status != StatusCode::OK && status != StatusCode::NO_CONTENT {
            return Err(ClientError::Status {
                url: u,
                status: status.as_u16(),
            });
        }
        let too_large = || ClientError::BodyTooLarge {
            url: u.clone(),
            limit,
        };
        if resp.content_length().is_some_and(|n| n > limit as u64) {
            return Err(too_large());
        }
        let mut body = Vec::new();
        while let Some(chunk) = timeout(self.config.silence_timeout, resp.chunk())
            .await
            .map_err(silent)?
            .map_err(classify)?
        {
            if body.len() + chunk.len() > limit {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        Ok((status, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An error whose cause is an `io::Error`, the shape reqwest hands back: it names the step
    /// it was in and keeps the reason underneath.
    #[derive(Debug)]
    struct SendFailure(std::io::Error);

    impl std::fmt::Display for SendFailure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "error sending request")
        }
    }

    impl std::error::Error for SendFailure {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    /// Two Windows runs of CI on 2026-11-25, 45696633313 and 45706928879, failed in
    /// `a_failed_connection_keeps_the_declared_access_and_says_nothing_can_be_sent` because a
    /// pooled connection to a server that had gone was reset as the request was sent, `os error
    /// 10054`, and reqwest called that a send failure rather than a connect failure. The reason
    /// shown then began "request to ... failed" and carried reqwest's own steps, where every
    /// other platform said "could not connect to". The reset is read out of the causes here.
    #[test]
    fn a_reset_under_a_send_failure_counts_as_a_connection_level_failure() {
        let reset = SendFailure(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        assert!(
            is_connection_level(&reset),
            "a reset under a send failure is the server being gone, not a new kind of fault"
        );
    }

    #[test]
    fn the_other_connection_level_kinds_count_and_a_document_fault_does_not() {
        for kind in [
            std::io::ErrorKind::ConnectionRefused,
            std::io::ErrorKind::ConnectionAborted,
            std::io::ErrorKind::NotConnected,
            std::io::ErrorKind::BrokenPipe,
        ] {
            let e = SendFailure(std::io::Error::from(kind));
            assert!(is_connection_level(&e), "{kind:?}");
        }
        let parse = SendFailure(std::io::Error::from(std::io::ErrorKind::InvalidData));
        assert!(
            !is_connection_level(&parse),
            "a fault in what the server sent is not the server being unreachable"
        );
    }

    #[test]
    fn urls() {
        let c = OscQueryClient::new(Url::parse("http://10.0.0.2:5678/ignored#x").unwrap()).unwrap();
        assert_eq!(c.http_host(), "10.0.0.2");
        assert_eq!(c.http_port(), 5678);
        assert_eq!(
            c.url_for("/", Some("HOST_INFO")).unwrap().as_str(),
            "http://10.0.0.2:5678/?HOST_INFO"
        );
        assert_eq!(
            c.url_for("/layer1/opacity", Some("VALUE"))
                .unwrap()
                .as_str(),
            "http://10.0.0.2:5678/layer1/opacity?VALUE"
        );
        assert_eq!(
            c.url_for("/a b/c#d", None).unwrap().as_str(),
            "http://10.0.0.2:5678/a%20b/c%23d"
        );
        assert!(c.url_for("relative", None).is_err());
    }

    #[test]
    fn ipv6_host() {
        let c = OscQueryClient::new(Url::parse("http://[::1]:8080").unwrap()).unwrap();
        assert_eq!(c.http_host(), "::1");
        assert_eq!(c.http_port(), 8080);
    }

    #[test]
    fn rejects_non_http() {
        assert!(OscQueryClient::new(Url::parse("ws://h:1").unwrap()).is_err());
    }
}
