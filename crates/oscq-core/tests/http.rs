//! The HTTP client and UDP sending against the synthetic server.

#![allow(clippy::unwrap_used)] // test code, unwrap is allowed outside production paths (PRD 11)

mod common;

use std::time::Duration;

use common::{
    OscReceiver, Reply, SyntheticServer, large_document, read_fixture,
    server_and_receiver_on_one_port, server_and_receiver_on_one_port_with,
};
use oscq_core::{
    AttributeReply, ClientConfig, ClientError, DocumentError, OscError, OscPath, OscQueryClient,
    OscUdpSender, PortSource, SendBlocked,
};
use rosc::{OscMessage, OscPacket, OscType};
use serde_json::json;

fn client(server: &SyntheticServer) -> OscQueryClient {
    OscQueryClient::new(server.base_url()).unwrap()
}

fn quick(server: &SyntheticServer) -> OscQueryClient {
    let config = ClientConfig {
        connect_timeout: Duration::from_millis(500),
        silence_timeout: Duration::from_millis(500),
        document_timeout: Duration::from_secs(2),
        max_body: 1024,
        ..ClientConfig::default()
    };
    OscQueryClient::with_config(server.base_url(), config).unwrap()
}

/// The common real world layout: OSC receiver on a different port from the HTTP server.
#[tokio::test]
async fn osc_port_differs_from_http_port() {
    let target = OscReceiver::bind("127.0.0.1:0").await.unwrap();
    let host_info = format!(
        r#"{{"NAME":"x","OSC_PORT":{},"EXTENSIONS":{{"VALUE":true}}}}"#,
        target.port()
    );
    let tree = read_fixture("documents/basic_tree.json");
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![
            ("/", Reply::json(tree.clone())),
            ("/?HOST_INFO", Reply::json(host_info)),
        ],
    )
    .await
    .unwrap();
    let c = client(&server);

    let (info, diags) = c.fetch_host_info().await.unwrap();
    assert!(diags.is_empty());
    let dest = info.osc_destination(c.http_host(), c.http_port()).unwrap();
    assert_eq!(dest.port, target.port());
    assert_ne!(dest.port, c.http_port());
    assert_eq!(dest.port_source, PortSource::Advertised);

    let doc = c.fetch_tree("/").await.unwrap();
    assert_eq!(doc.raw.as_bytes(), tree.as_slice(), "raw body kept exactly");
    let bar = doc.report.root.find("/bar").unwrap();
    assert!(bar.effective_access(info.supports("VALUE")).writable());

    let mut sender = OscUdpSender::new();
    sender
        .send_message(
            &dest,
            bar.path.as_ref().unwrap(),
            bar.signature.as_ref().unwrap(),
            vec![OscType::Float(4.4), OscType::Double(60.0)],
        )
        .await
        .unwrap();
    assert_eq!(
        target.recv().await,
        OscPacket::Message(OscMessage {
            addr: "/bar".into(),
            args: vec![OscType::Int(4), OscType::Int(60)],
        })
    );
}

/// `OSC_PORT` absent: the HTTP port is used, and the packet really arrives there over UDP. The
/// receiver and the server are each bound on that number, neither assumed free.
#[tokio::test]
async fn osc_port_absent_sends_to_http_port() {
    let (server, target) = server_and_receiver_on_one_port(vec![(
        "/?HOST_INFO",
        Reply::json(read_fixture("host_info/no_osc_port.json")),
    )])
    .await;
    assert_eq!(server.addr.port(), target.port());
    let c = client(&server);
    let (info, _) = c.fetch_host_info().await.unwrap();
    let dest = info.osc_destination(c.http_host(), c.http_port()).unwrap();
    assert_eq!(
        (dest.port, dest.port_source),
        (c.http_port(), PortSource::InferredFromHttp)
    );

    let sig = oscq_core::TypeSignature::parse("f").unwrap();
    let path = OscPath::parse("/level").unwrap();
    OscUdpSender::new()
        .send_message(&dest, &path, &sig, vec![OscType::Int(1)])
        .await
        .unwrap();
    assert_eq!(
        target.recv().await,
        OscPacket::Message(OscMessage {
            addr: "/level".into(),
            args: vec![OscType::Float(1.0)]
        })
    );
}

/// A number the server could bind in TCP and the receiver cannot bind in UDP is left for
/// another: here the first number is taken in UDP, and the second attempt holds. The pair is
/// built TCP first since Windows reserves TCP ranges it does not reserve in UDP, so the side
/// that can be refused, and the side this test occupies, is UDP.
#[tokio::test]
async fn a_port_refused_in_udp_is_left_for_another() {
    let mut held = Vec::new();
    let mut first = None;
    let ((server, receiver), attempts) = server_and_receiver_on_one_port_with(
        vec![("/?HOST_INFO", Reply::json(r#"{"NAME":"x"}"#))],
        |port| {
            if first.is_none() {
                first = Some(port);
                // Best effort: if the system refuses this number in UDP too, the helper's own
                // bind refuses it for the same reason and the number is left all the same.
                held.extend(std::net::UdpSocket::bind(("127.0.0.1", port)));
            }
        },
    )
    .await;
    assert!(
        attempts >= 2,
        "the number taken in UDP was left, another was tried: {attempts} attempt(s)"
    );
    assert_ne!(Some(server.addr.port()), first);
    assert_eq!(server.addr.port(), receiver.port());
}

#[tokio::test]
async fn tcp_transport_refuses_to_send() {
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![(
            "/?HOST_INFO",
            Reply::json(read_fixture("host_info/tcp.json")),
        )],
    )
    .await
    .unwrap();
    let c = client(&server);
    let (info, _) = c.fetch_host_info().await.unwrap();
    let dest = info.osc_destination(c.http_host(), c.http_port()).unwrap();
    let sig = oscq_core::TypeSignature::parse("f").unwrap();
    let err = OscUdpSender::new()
        .send_message(
            &dest,
            &OscPath::parse("/x").unwrap(),
            &sig,
            vec![OscType::Float(1.0)],
        )
        .await
        .unwrap_err();
    assert!(matches!(err, OscError::Blocked(SendBlocked::TcpTransport)));
}

#[tokio::test]
async fn attribute_queries_200_empty_and_204() {
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![
            ("/foo?VALUE", Reply::json(r#"{"VALUE":[0.5]}"#)),
            ("/baz?TYPE", Reply::json("{}")),
            (
                "/foo?CLIPMODE",
                Reply::json(r#"{"DESCRIPTION":"ignores the query"}"#),
            ),
            ("/silent?VALUE", Reply::NoContent),
            ("/missing?VALUE", Reply::Body(404, Vec::new())),
        ],
    )
    .await
    .unwrap();
    let c = client(&server);
    assert_eq!(
        c.fetch_attribute("/foo", "VALUE").await.unwrap(),
        AttributeReply::Value(json!([0.5]))
    );
    assert_eq!(
        c.fetch_attribute("/baz", "TYPE").await.unwrap(),
        AttributeReply::Unsupported
    );
    assert_eq!(
        c.fetch_attribute("/foo", "CLIPMODE").await.unwrap(),
        AttributeReply::Unsupported
    );
    assert_eq!(
        c.fetch_attribute("/silent", "VALUE").await.unwrap(),
        AttributeReply::NoContent
    );
    assert!(matches!(
        c.fetch_attribute("/missing", "VALUE").await,
        Err(ClientError::Status { status: 404, .. })
    ));
}

#[tokio::test]
async fn error_statuses() {
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![
            ("/bad", Reply::Body(400, Vec::new())),
            ("/boom", Reply::Body(500, b"{}".to_vec())),
            ("/empty", Reply::NoContent),
        ],
    )
    .await
    .unwrap();
    let c = client(&server);
    for (path, code) in [("/bad", 400), ("/boom", 500), ("/nowhere", 404)] {
        match c.fetch_tree(path).await {
            Err(ClientError::Status { status, .. }) => assert_eq!(status, code, "{path}"),
            other => panic!("{path}: {other:?}"),
        }
    }
    assert!(matches!(
        c.fetch_tree("/empty").await,
        Err(ClientError::NoDocument { .. })
    ));
}

#[tokio::test]
async fn host_info_missing() {
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![("/", Reply::json(r#"{"FULL_PATH":"/"}"#))],
    )
    .await
    .unwrap();
    let c = client(&server);
    assert!(c.fetch_tree("/").await.is_ok(), "browsable");
    assert!(matches!(
        c.fetch_host_info().await,
        Err(ClientError::Status { status: 404, .. })
    ));
}

#[tokio::test]
async fn connection_refused() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let c = OscQueryClient::new(url::Url::parse(&format!("http://{addr}")).unwrap()).unwrap();
    let err = c.fetch_tree("/").await.unwrap_err();
    assert!(matches!(err, ClientError::Connect { .. }), "{err:?}");
    assert!(err.is_unreachable());
    // The message gives the system's reason, the one a plain connect gets, not only reqwest's
    // "error sending request".
    let reason = std::net::TcpStream::connect(addr).unwrap_err().to_string();
    let text = err.to_string();
    assert!(text.contains(&reason), "{text:?} does not say {reason:?}");
}

/// A name that resolves to an IPv6 address first, where nothing listens, then to the IPv4
/// address the server listens on, as `localhost` does on macOS with Max 9 on 127.0.0.1 only.
/// Every address is tried before an error is returned.
#[tokio::test]
async fn a_name_resolving_ipv6_first_reaches_an_ipv4_only_server() {
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![
            ("/", Reply::json(read_fixture("documents/basic_tree.json"))),
            ("/?HOST_INFO", Reply::json(r#"{"NAME":"v4 only"}"#)),
        ],
    )
    .await
    .unwrap();
    let port = server.addr.port();
    let config = ClientConfig {
        resolve: vec![(
            "dual-stack.test".to_owned(),
            vec![
                format!("[::1]:{port}").parse().unwrap(),
                format!("127.0.0.1:{port}").parse().unwrap(),
            ],
        )],
        ..ClientConfig::default()
    };
    let base = url::Url::parse(&format!("http://dual-stack.test:{port}")).unwrap();
    let c = OscQueryClient::with_config(base, config).unwrap();
    let (info, _) = c.fetch_host_info().await.unwrap();
    assert_eq!(info.name.as_deref(), Some("v4 only"));
    assert!(c.fetch_tree("/").await.is_ok());
}

#[tokio::test]
async fn timeout() {
    let server = SyntheticServer::start("127.0.0.1:0", vec![("/", Reply::Hang)])
        .await
        .unwrap();
    assert!(matches!(
        quick(&server).fetch_tree("/").await,
        Err(ClientError::Timeout { .. })
    ));
}

/// A large tree is read for as long as its body keeps coming: 8 pieces 150 ms apart take 1.05 s,
/// twice the 500 ms of silence allowed here, and no silence of it lasts that long.
#[tokio::test]
async fn a_body_that_keeps_coming_is_read_past_the_timeout() {
    let body = br#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"i"}}}"#;
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![(
            "/",
            Reply::Paced(8, Duration::from_millis(150), body.to_vec()),
        )],
    )
    .await
    .unwrap();
    let start = std::time::Instant::now();
    let doc = quick(&server).fetch_tree("/").await.unwrap();
    assert_eq!(doc.raw.as_bytes(), body, "whole");
    assert!(
        start.elapsed() > Duration::from_millis(1000),
        "the body did take longer than the timeout"
    );
}

/// LiveOSCQuery builds the whole document before it sends its first byte: that silence is the
/// server at work, and a document is waited for longer than a piece of one.
#[tokio::test]
async fn a_document_the_server_takes_long_to_build_is_waited_for() {
    let body = br#"{"FULL_PATH":"/","CONTENTS":{}}"#;
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![(
            "/",
            Reply::After(Duration::from_millis(900), Box::new(Reply::json(*body))),
        )],
    )
    .await
    .unwrap();
    assert!(quick(&server).fetch_tree("/").await.is_ok());
}

/// The other side of the two tests above: a body that stops coming is given up on.
#[tokio::test]
async fn a_body_that_stops_coming_is_given_up_on() {
    let body = br#"{"FULL_PATH":"/","CONTENTS":{}}"#;
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![("/", Reply::Paced(2, Duration::from_secs(60), body.to_vec()))],
    )
    .await
    .unwrap();
    let start = std::time::Instant::now();
    assert!(matches!(
        quick(&server).fetch_tree("/").await,
        Err(ClientError::Timeout { .. })
    ));
    assert!(
        start.elapsed() < Duration::from_millis(1500),
        "on the silence between two pieces, not on the longer wait for an answer"
    );
}

#[tokio::test]
async fn body_not_json_or_not_an_address_space() {
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![
            ("/", Reply::json(read_fixture("documents/not_json.txt"))),
            (
                "/a",
                Reply::json(read_fixture("documents/not_an_address_space.json")),
            ),
            ("/?HOST_INFO", Reply::json("[]")),
        ],
    )
    .await
    .unwrap();
    let c = client(&server);
    assert!(matches!(
        c.fetch_tree("/").await,
        Err(ClientError::Document {
            source: DocumentError::NotJson(_),
            ..
        })
    ));
    assert!(matches!(
        c.fetch_tree("/a").await,
        Err(ClientError::Document {
            source: DocumentError::NotAnAddressSpace,
            ..
        })
    ));
    assert!(matches!(
        c.fetch_host_info().await,
        Err(ClientError::Document {
            source: DocumentError::NotAnObject,
            ..
        })
    ));
}

#[tokio::test]
async fn body_size_cap() {
    let big = large_document(100);
    assert!(big.len() > 1024);
    let server = SyntheticServer::start("127.0.0.1:0", vec![("/", Reply::json(big))])
        .await
        .unwrap();
    assert!(matches!(
        quick(&server).fetch_tree("/").await,
        Err(ClientError::BodyTooLarge { limit: 1024, .. })
    ));
}

/// The size of the tree LiveOSCQuery served from a real Live set on 2026-12-21, in bytes.
const LIVE_SET_BODY: usize = 268_832_046;

/// A tree of exactly `len` bytes: one method whose description fills what the rest leaves. The
/// size is what is under test, not the number of nodes.
fn document_of(len: usize) -> Vec<u8> {
    let head = r#"{"FULL_PATH":"/","CONTENTS":{"a":{"FULL_PATH":"/a","TYPE":"f","DESCRIPTION":""#;
    let tail = r#""}}}"#;
    let mut body = Vec::with_capacity(len);
    body.extend_from_slice(head.as_bytes());
    body.resize(len - tail.len(), b'x');
    body.extend_from_slice(tail.as_bytes());
    assert_eq!(body.len(), len);
    body
}

/// A client as the application makes it reads a tree of the size a real Live set gave.
#[tokio::test]
async fn a_tree_the_size_of_a_real_live_set_is_read() {
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![("/", Reply::json(document_of(LIVE_SET_BODY)))],
    )
    .await
    .unwrap();
    // Not `unwrap`, nor the document in a message: either would print the body.
    match client(&server).fetch_tree("/").await {
        Ok(doc) => {
            assert_eq!(doc.raw.len(), LIVE_SET_BODY);
            assert_eq!(doc.report.root.count(), 2);
        }
        Err(e) => panic!("a tree of {LIVE_SET_BODY} bytes was refused: {e}"),
    }
}

/// What a document is allowed, the reply to a query is not: it does not grow with the tree.
#[tokio::test]
async fn the_reply_to_a_query_keeps_a_limit_of_its_own() {
    const OVER: usize = 64 * 1024 * 1024 + 1;
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![
            ("/?HOST_INFO", Reply::json(vec![b' '; OVER])),
            ("/a?VALUE", Reply::json(vec![b' '; OVER])),
        ],
    )
    .await
    .unwrap();
    let c = client(&server);
    let too_large = |e: Option<ClientError>| matches!(e, Some(ClientError::BodyTooLarge { limit, .. }) if limit == OVER - 1);
    assert!(too_large(c.fetch_host_info().await.err()));
    assert!(too_large(c.fetch_attribute("/a", "VALUE").await.err()));
}

#[tokio::test]
async fn five_thousand_node_document_over_http() {
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![("/", Reply::json(large_document(5000)))],
    )
    .await
    .unwrap();
    let doc = client(&server).fetch_tree("/").await.unwrap();
    assert_eq!(doc.report.root.count(), 5051);
}

#[tokio::test]
async fn subtree_and_encoded_paths() {
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![("/baz", Reply::json(r#"{"FULL_PATH":"/baz","CONTENTS":{}}"#))],
    )
    .await
    .unwrap();
    let doc = client(&server).fetch_tree("/baz").await.unwrap();
    assert_eq!(doc.report.root.full_path, "/baz");
}

/// IPv6 only server: HTTP over `[::1]` and OSC to an IPv6 receiver.
#[tokio::test]
async fn ipv6_only() {
    let target = OscReceiver::bind("[::1]:0").await.unwrap();
    let host_info = format!(r#"{{"OSC_IP":"::1","OSC_PORT":{}}}"#, target.port());
    let server = SyntheticServer::start(
        "[::1]:0",
        vec![
            ("/", Reply::json(read_fixture("documents/basic_tree.json"))),
            ("/?HOST_INFO", Reply::json(host_info)),
        ],
    )
    .await
    .unwrap();
    let c = client(&server);
    assert_eq!(c.http_host(), "::1");
    assert_eq!(c.fetch_tree("/").await.unwrap().report.root.count(), 5);
    let (info, _) = c.fetch_host_info().await.unwrap();
    let dest = info.osc_destination(c.http_host(), c.http_port()).unwrap();
    let sig = oscq_core::TypeSignature::parse("s").unwrap();
    OscUdpSender::new()
        .send_message(
            &dest,
            &OscPath::parse("/baz/qux").unwrap(),
            &sig,
            vec![OscType::String("full".into())],
        )
        .await
        .unwrap();
    assert_eq!(
        target.recv().await,
        OscPacket::Message(OscMessage {
            addr: "/baz/qux".into(),
            args: vec![OscType::String("full".into())]
        })
    );
}
