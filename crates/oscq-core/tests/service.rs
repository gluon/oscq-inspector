//! The network service end to end against the synthetic server: commands in, events out.

#![allow(clippy::unwrap_used)] // test code, unwrap is allowed outside production paths (PRD 11)

mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use common::{
    EVERY_TARGET, Harness, OscReceiver, Reply, SyntheticServer, harness, large_routes, read_fixture,
};
use oscq_core::{
    AttributeReply, BlockMessage, Command, Direction, Event, OscPath, PortSource, ServerId,
    TransportState, TypeSignature,
};
use rosc::{OscMessage, OscPacket, OscType};
use serde_json::json;

async fn helper_like(target_port: u16) -> SyntheticServer {
    let host_info =
        format!(r#"{{"NAME":"x","OSC_PORT":{target_port},"EXTENSIONS":{{"VALUE":true}}}}"#);
    SyntheticServer::start(
        "127.0.0.1:0",
        vec![
            ("/", Reply::json(read_fixture("documents/basic_tree.json"))),
            ("/?HOST_INFO", Reply::json(host_info)),
            ("/baz", Reply::json(r#"{"FULL_PATH":"/baz","CONTENTS":{}}"#)),
            ("/bar?VALUE", Reply::json(r#"{"VALUE":[7,60]}"#)),
        ],
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_loads_host_info_then_tree() {
    let target = OscReceiver::bind("127.0.0.1:0").await.unwrap();
    let server = helper_like(target.port()).await;
    let h = harness();
    let id = ServerId::next();
    h.commands
        .send(Command::Connect {
            server_id: id,
            http_base: server.base_url(),
        })
        .unwrap();
    let seen = h
        .until(|e| {
            matches!(
                e,
                Event::TransportState {
                    state: TransportState::HttpOnly,
                    ..
                }
            )
        })
        .await;
    let dest = seen
        .iter()
        .find_map(|e| match e {
            Event::HostInfo { destination, .. } => Some(destination.clone().unwrap()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        (dest.port, dest.port_source),
        (target.port(), PortSource::Advertised)
    );
    let tree = seen
        .iter()
        .find_map(|e| match e {
            Event::TreeLoaded { raw, report, .. } => Some((raw.clone(), report.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(tree.1.root.count(), 5);
    assert_eq!(
        tree.0.as_bytes(),
        read_fixture("documents/basic_tree.json").as_slice()
    );
    // notify runs right after each send, so it may lag the receiver by a moment.
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while h.notified.load(Ordering::SeqCst) < seen.len() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        h.notified.load(Ordering::SeqCst) >= seen.len(),
        "notify after every event"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn send_reaches_the_target_is_logged_and_refreshed() {
    let target = OscReceiver::bind("127.0.0.1:0").await.unwrap();
    let server = helper_like(target.port()).await;
    let h = harness();
    let id = ServerId::next();
    h.commands
        .send(Command::Connect {
            server_id: id,
            http_base: server.base_url(),
        })
        .unwrap();
    h.until(|e| {
        matches!(
            e,
            Event::TransportState {
                state: TransportState::HttpOnly,
                ..
            }
        )
    })
    .await;

    h.commands
        .send(Command::SendOsc {
            server_id: id,
            path: OscPath::parse("/bar").unwrap(),
            signature: TypeSignature::parse("ii").unwrap(),
            args: vec![OscType::Double(6.6), OscType::Long(60)],
            refresh_after: true,
        })
        .unwrap();
    assert_eq!(
        target.recv().await,
        OscPacket::Message(OscMessage {
            addr: "/bar".into(),
            args: vec![OscType::Int(7), OscType::Int(60)]
        })
    );
    let seen = h.until(|e| matches!(e, Event::ValueChanged { .. })).await;
    let traffic = seen
        .iter()
        .find_map(|e| match e {
            Event::TrafficLogged(t) => Some(t.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        (
            traffic.direction,
            traffic.path.as_str(),
            traffic.type_tags.as_str()
        ),
        (Direction::Out, "/bar", "ii")
    );
    assert_eq!(traffic.args, vec![OscType::Int(7), OscType::Int(60)]);
    let Some(Event::ValueChanged { path, value, .. }) = seen.last() else {
        panic!();
    };
    assert_eq!(path, "/bar");
    assert_eq!(value, &AttributeReply::Value(json!([7, 60])));
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_subtree_and_value() {
    let target = OscReceiver::bind("127.0.0.1:0").await.unwrap();
    let server = helper_like(target.port()).await;
    let h = harness();
    let id = ServerId::next();
    h.commands
        .send(Command::Connect {
            server_id: id,
            http_base: server.base_url(),
        })
        .unwrap();
    h.until(|e| {
        matches!(
            e,
            Event::TransportState {
                state: TransportState::HttpOnly,
                ..
            }
        )
    })
    .await;
    h.commands
        .send(Command::RefreshTree {
            server_id: id,
            from_path: "/baz".into(),
        })
        .unwrap();
    let seen = h.until(|e| matches!(e, Event::SubtreeLoaded { .. })).await;
    let Some(Event::SubtreeLoaded { path, report, .. }) = seen.last() else {
        panic!();
    };
    assert_eq!(
        (path.as_str(), report.root.full_path.as_str()),
        ("/baz", "/baz")
    );
    h.commands
        .send(Command::RefreshValue {
            server_id: id,
            path: "/nothing".into(),
        })
        .unwrap();
    let seen = h.until(|e| matches!(e, Event::Error { .. })).await;
    let Some(Event::Error { error, .. }) = seen.last() else {
        panic!();
    };
    assert_eq!(error.path.as_deref(), Some("/nothing"));
    assert!(error.message.contains("404"), "{}", error.message);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_host_info_is_browsable_but_send_is_refused_with_reason() {
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![("/", Reply::json(read_fixture("documents/basic_tree.json")))],
    )
    .await
    .unwrap();
    let h = harness();
    let id = ServerId::next();
    h.commands
        .send(Command::Connect {
            server_id: id,
            http_base: server.base_url(),
        })
        .unwrap();
    let seen = h
        .until(|e| {
            matches!(
                e,
                Event::TransportState {
                    state: TransportState::HttpOnly,
                    ..
                }
            )
        })
        .await;
    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::HostInfoUnavailable { .. }))
    );
    assert!(seen.iter().any(|e| matches!(e, Event::TreeLoaded { .. })));
    h.commands
        .send(Command::SendOsc {
            server_id: id,
            path: OscPath::parse("/bar").unwrap(),
            signature: TypeSignature::parse("ii").unwrap(),
            args: vec![OscType::Int(1), OscType::Int(2)],
            refresh_after: false,
        })
        .unwrap();
    let seen = h.until(|e| matches!(e, Event::Error { .. })).await;
    let Some(Event::Error { error, .. }) = seen.last() else {
        panic!();
    };
    assert!(
        error.message.contains("not controllable"),
        "{}",
        error.message
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_connection_fails_and_disconnect_is_reported() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let h = harness();
    let id = ServerId::next();
    h.commands
        .send(Command::Connect {
            server_id: id,
            http_base: url::Url::parse(&format!("http://{addr}")).unwrap(),
        })
        .unwrap();
    h.until(|e| {
        matches!(
            e,
            Event::TransportState {
                state: TransportState::Failed(_),
                ..
            }
        )
    })
    .await;
    h.commands
        .send(Command::Disconnect { server_id: id })
        .unwrap();
    h.until(|e| {
        matches!(
            e,
            Event::TransportState {
                state: TransportState::Disconnected,
                ..
            }
        )
    })
    .await;
}

/// Max 9 answers `/?HOST_INFO` with its whole tree and announces no WebSocket. The connection
/// still succeeds: `HOST_INFO` defaults, OSC on the HTTP port, the single WebSocket attempt on
/// the HTTP address fails silently, and no error is raised at any point.
#[tokio::test(flavor = "multi_thread")]
async fn max_ignoring_host_info_connects_without_error() {
    let tree = read_fixture("max-root.json");
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![
            ("/", Reply::json(tree.clone())),
            (
                "/?HOST_INFO",
                Reply::json(read_fixture("max-hostinfo.json")),
            ),
        ],
    )
    .await
    .unwrap();
    let h = harness();
    let id = ServerId::next();
    h.commands
        .send(Command::Connect {
            server_id: id,
            http_base: server.base_url(),
        })
        .unwrap();
    let seen = h
        .until(|e| {
            matches!(
                e,
                Event::TransportState {
                    state: TransportState::HttpOnly,
                    ..
                }
            )
        })
        .await;
    let (info, destination) = seen
        .iter()
        .find_map(|e| match e {
            Event::HostInfo {
                info, destination, ..
            } => Some((info.clone(), destination.clone().unwrap())),
            _ => None,
        })
        .unwrap();
    assert!(info.query_ignored);
    assert_eq!(
        (destination.port, destination.port_source),
        (server.addr.port(), PortSource::InferredFromHttp)
    );
    let loaded = seen
        .iter()
        .find_map(|e| match e {
            Event::TreeLoaded { report, .. } => Some(report.root.count()),
            _ => None,
        })
        .unwrap();
    assert_eq!(loaded, 36);
    // The WebSocket attempt on the HTTP address is refused by a plain HTTP server.
    let later = h.quiet(Duration::from_millis(1500)).await;
    assert!(
        seen.iter()
            .chain(&later)
            .all(|e| !matches!(e, Event::Error { .. } | Event::HostInfoUnavailable { .. })),
        "{seen:?} {later:?}"
    );
    assert!(
        later
            .iter()
            .all(|e| !matches!(e, Event::TransportState { .. })),
        "refresh only stays, silently: {later:?}"
    );
}

/// Max 9: OSCQuery on one port, OSC received on another, `HOST_INFO` ignored, so the OSC port is
/// inferred from the HTTP port and wrong. The user's port replaces it, is what sends go to, and
/// stays across a reconnection; cleared, the port is inferred again.
#[tokio::test(flavor = "multi_thread")]
async fn a_user_port_replaces_the_inferred_one_and_survives_a_reconnection() {
    let osc = OscReceiver::bind("127.0.0.1:0").await.unwrap();
    let tree = read_fixture("max-root.json");
    let server = SyntheticServer::start(
        "127.0.0.1:0",
        vec![
            ("/", Reply::json(tree)),
            (
                "/?HOST_INFO",
                Reply::json(read_fixture("max-hostinfo.json")),
            ),
        ],
    )
    .await
    .unwrap();
    let http_port = server.addr.port();
    let h = harness();
    let id = ServerId::next();
    let destination_of = |events: &[Event]| {
        events
            .iter()
            .rev()
            .find_map(|e| match e {
                Event::HostInfo { destination, .. } => destination.clone().ok(),
                _ => None,
            })
            .map(|d| (d.port, d.port_source))
    };
    let connect = || {
        h.commands
            .send(Command::Connect {
                server_id: id,
                http_base: server.base_url(),
            })
            .unwrap();
    };
    let connected = |e: &Event| {
        matches!(
            e,
            Event::TransportState {
                state: TransportState::HttpOnly,
                ..
            }
        )
    };
    connect();
    let seen = h.until(connected).await;
    assert_eq!(
        destination_of(&seen),
        Some((http_port, PortSource::InferredFromHttp))
    );

    h.commands
        .send(Command::SetOscPort {
            server_id: id,
            port: Some(osc.port()),
        })
        .unwrap();
    let seen = h.until(|e| matches!(e, Event::HostInfo { .. })).await;
    assert_eq!(destination_of(&seen), Some((osc.port(), PortSource::User)));
    let send = || {
        h.commands
            .send(Command::SendOsc {
                server_id: id,
                path: OscPath::parse("/test/param/fader/normalized").unwrap(),
                signature: TypeSignature::parse("f").unwrap(),
                args: vec![OscType::Double(0.5)],
                refresh_after: false,
            })
            .unwrap();
    };
    send();
    assert_eq!(
        osc.recv().await,
        OscPacket::Message(OscMessage {
            addr: "/test/param/fader/normalized".into(),
            args: vec![OscType::Float(0.5)]
        })
    );

    connect();
    let seen = h.until(connected).await;
    assert_eq!(
        destination_of(&seen),
        Some((osc.port(), PortSource::User)),
        "the inference of the new connection does not replace the user's port"
    );
    send();
    assert!(matches!(osc.recv().await, OscPacket::Message(_)));

    h.commands
        .send(Command::SetOscPort {
            server_id: id,
            port: None,
        })
        .unwrap();
    let seen = h.until(|e| matches!(e, Event::HostInfo { .. })).await;
    assert_eq!(
        destination_of(&seen),
        Some((http_port, PortSource::InferredFromHttp))
    );
}

/// A preset recall: every message of the block goes out as its own packet, and the log gets one
/// entry, the block, holding the messages sent. A message that cannot be sent is reported and
/// left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_sends_each_message_and_logs_one_entry() {
    let target = OscReceiver::bind("127.0.0.1:0").await.unwrap();
    let server = helper_like(target.port()).await;
    let h = harness();
    let id = ServerId::next();
    h.commands
        .send(Command::Connect {
            server_id: id,
            http_base: server.base_url(),
        })
        .unwrap();
    h.until(|e| {
        matches!(
            e,
            Event::TransportState {
                state: TransportState::HttpOnly,
                ..
            }
        )
    })
    .await;
    let message = |path: &str, sig: &str, args: Vec<OscType>| BlockMessage {
        path: OscPath::parse(path).unwrap(),
        signature: TypeSignature::parse(sig).unwrap(),
        args,
        refresh_after: false,
    };
    h.commands
        .send(Command::SendBlock {
            server_id: id,
            label: "preset 03".into(),
            messages: vec![
                message("/a", "f", vec![OscType::Double(0.25)]),
                message("/b", "i", vec![OscType::String("not a number".into())]),
                message("/c", "s", vec![OscType::String("x".into())]),
            ],
        })
        .unwrap();
    let mut got = Vec::new();
    for _ in 0..2 {
        if let OscPacket::Message(m) = target.recv().await {
            got.push(m.addr);
        }
    }
    assert_eq!(got, ["/a", "/c"]);
    let seen = h.until(|e| matches!(e, Event::TrafficLogged(_))).await;
    let blocks: Vec<_> = seen
        .iter()
        .filter_map(|e| match e {
            Event::TrafficLogged(r) => Some(r),
            _ => None,
        })
        .collect();
    assert_eq!(blocks.len(), 1, "one entry for the block: {seen:?}");
    let block = blocks[0];
    assert_eq!(
        (block.path.as_str(), block.direction),
        ("preset 03", Direction::Out)
    );
    let inside: Vec<&str> = block.block.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(inside, ["/a", "/c"]);
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::Error { error, .. } if error.path.as_deref() == Some("/b")
        )),
        "the message not sent is reported: {seen:?}"
    );
}

/// The server of [`large_routes`], each value answered after `delay`, or never without one.
async fn slow_values(n: usize, osc_port: u16, delay: Option<Duration>) -> SyntheticServer {
    let mut routes = large_routes(n, osc_port);
    for (target, reply) in &mut routes {
        if target.ends_with("?VALUE") {
            *reply = match delay {
                Some(d) => Reply::After(d, Box::new(reply.clone())),
                None => Reply::Hang,
            };
        }
    }
    SyntheticServer::start("127.0.0.1:0", common::borrowed(&routes))
        .await
        .unwrap()
}

/// Connects to the server of [`large_routes`] at `base`.
async fn connect_to(h: &Harness, base: url::Url) -> ServerId {
    let id = ServerId::next();
    h.commands
        .send(Command::Connect {
            server_id: id,
            http_base: base,
        })
        .unwrap();
    h.until(|e| {
        matches!(
            e,
            Event::TransportState {
                state: TransportState::HttpOnly,
                ..
            }
        )
    })
    .await;
    id
}

/// Sends the first `n` values of [`large_routes`] as a preset recall does, each to be read back.
fn recall(h: &Harness, id: ServerId, n: usize) {
    let messages = (0..n)
        .map(|i| BlockMessage {
            path: OscPath::parse(&format!("/g{}/p{i}", i / 100)).unwrap(),
            signature: TypeSignature::parse("f").unwrap(),
            args: vec![OscType::Double(0.5)],
            refresh_after: true,
        })
        .collect();
    h.commands
        .send(Command::SendBlock {
            server_id: id,
            label: "preset 01".into(),
            messages,
        })
        .unwrap();
}

/// A recall of 4 814 values, as met in Live on 2026-12-23, in a process allowed 256 open files,
/// what macOS gives an application opened from the Finder: every value is read back, and none
/// fails for want of a file. The client runs in a process of its own, this test run again under
/// that limit; the server stays in this one, whose files are not counted.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_large_recall_is_read_back_within_256_open_files() {
    const VALUES: usize = 4814;
    const CHILD: &str = "OSCQ_CORE_FEW_FILES";
    if let Ok(base) = std::env::var(CHILD) {
        let h = harness();
        let id = connect_to(&h, base.parse().unwrap()).await;
        recall(&h, id, VALUES);
        let mut read = 0;
        h.until(|e| match e {
            Event::Error { error, .. } => {
                panic!(
                    "{read} values read, then {:?}: {}",
                    error.path, error.message
                )
            }
            Event::ValueChanged { .. } => {
                read += 1;
                read == VALUES
            }
            _ => false,
        })
        .await;
        return;
    }
    let osc = OscReceiver::bind("127.0.0.1:0").await.unwrap();
    let server = slow_values(VALUES, osc.port(), Some(Duration::from_millis(5))).await;
    let child = std::process::Command::new("sh")
        .args(["-c", r#"ulimit -n 256 && exec "$0" "$@""#])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_large_recall_is_read_back_within_256_open_files",
            "--nocapture",
        ])
        .env(CHILD, server.base_url().as_str())
        .output();
    let out = child.unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The values of a recall are read a few at a time, and one asked for again while its reading
/// still waits is read once: that reading, made later, answers both.
#[tokio::test(flavor = "multi_thread")]
async fn values_are_read_a_few_at_a_time_and_once_while_they_wait() {
    const VALUES: usize = 200;
    let osc = OscReceiver::bind("127.0.0.1:0").await.unwrap();
    let server = slow_values(VALUES, osc.port(), Some(Duration::from_millis(20))).await;
    let h = harness();
    let id = connect_to(&h, server.base_url()).await;
    recall(&h, id, VALUES);
    recall(&h, id, VALUES);
    let mut read = std::collections::HashSet::new();
    h.until(|e| {
        if let Event::ValueChanged { path, .. } = e {
            read.insert(path.clone());
        }
        read.len() == VALUES
    })
    .await;
    h.quiet(Duration::from_millis(300)).await;
    let most = server.ws.most_in_flight(EVERY_TARGET);
    assert!((2..=8).contains(&most), "{most} requests at once");
    let asked = server.ws.requests().len();
    // The few being read when the second recall comes are read again, being older than it.
    assert!(asked <= VALUES + 16 + 3, "{asked} requests");
}

/// A server that stops answering is not asked, one timeout after the other, for every value
/// still waiting: the first failures end the wait.
#[tokio::test(flavor = "multi_thread")]
async fn values_still_waiting_are_given_up_when_the_server_stops_answering() {
    let osc = OscReceiver::bind("127.0.0.1:0").await.unwrap();
    let server = slow_values(200, osc.port(), None).await;
    let h = common::harness_reading(oscq_core::ClientConfig {
        silence_timeout: Duration::from_millis(500),
        ..oscq_core::ClientConfig::default()
    });
    let id = connect_to(&h, server.base_url()).await;
    recall(&h, id, 200);
    h.until(|e| matches!(e, Event::Error { .. })).await;
    h.quiet(Duration::from_millis(1500)).await;
    let requests = server.ws.requests();
    let asked = requests.iter().filter(|r| r.ends_with("?VALUE")).count();
    assert!(
        asked <= 8,
        "{asked} values asked of a server that is silent"
    );
}
