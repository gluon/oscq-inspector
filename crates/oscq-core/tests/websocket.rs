//! The WebSocket part of the service against the synthetic server: listens, value frames,
//! structure commands, reconnection, and the fallback to refresh only.

#![allow(clippy::unwrap_used)] // test code, unwrap is allowed outside production paths (PRD 11)

mod common;

use std::time::Duration;

use common::{Harness, OscReceiver, Push, Reply, SyntheticServer, harness};
use oscq_core::{
    AttributeReply, Command, Direction, Event, OscPath, ServerId, TransportState, TypeSignature,
};
use rosc::{OscBundle, OscMessage, OscPacket, OscTime, OscType};
use serde_json::json;

const TREE: &str = r#"{"FULL_PATH":"/","CONTENTS":{
    "a":{"FULL_PATH":"/a","CONTENTS":{
        "x":{"FULL_PATH":"/a/x","TYPE":"f","ACCESS":3,"VALUE":[0.1]},
        "y":{"FULL_PATH":"/a/y","TYPE":"f","ACCESS":3,"VALUE":[0.2]}}},
    "b":{"FULL_PATH":"/b","TYPE":"i","ACCESS":3,"VALUE":[1]}}}"#;
const SUBTREE_A: &str = r#"{"FULL_PATH":"/a","CONTENTS":{
    "x":{"FULL_PATH":"/a/x","TYPE":"f","ACCESS":3,"VALUE":[0.1]}}}"#;

const ADDED_Z: &str = r#"{"FULL_PATH":"/a/z","TYPE":"f","ACCESS":3,"VALUE":[0.3]}"#;

fn routes(host_info: String) -> Vec<(&'static str, Reply)> {
    vec![
        ("/", Reply::json(TREE)),
        ("/a", Reply::json(SUBTREE_A)),
        ("/a/z", Reply::json(ADDED_Z)),
        ("/?HOST_INFO", Reply::json(host_info)),
    ]
}

fn text(command: &str, data: serde_json::Value) -> Push {
    Push::Text(json!({"COMMAND": command, "DATA": data}).to_string())
}

/// HTTP and WebSocket on one port, `WS_IP` and `WS_PORT` not given: the default address.
async fn same_port_server() -> SyntheticServer {
    let host_info = r#"{"NAME":"syn","EXTENSIONS":{"LISTEN":true,"VALUE":true}}"#.to_owned();
    SyntheticServer::start_ws("127.0.0.1:0", routes(host_info))
        .await
        .unwrap()
}

fn is_state(e: &Event, want: fn(&TransportState) -> bool) -> bool {
    matches!(e, Event::TransportState { state, .. } if want(state))
}

fn open(s: &TransportState) -> bool {
    *s == TransportState::WebSocketOpen
}

fn live(s: &TransportState) -> bool {
    *s == TransportState::WebSocketLive
}

fn states(seen: &[Event]) -> Vec<TransportState> {
    seen.iter()
        .filter_map(|e| match e {
            Event::TransportState { state, .. } => Some(state.clone()),
            _ => None,
        })
        .collect()
}

fn lost(s: &TransportState) -> bool {
    matches!(s, TransportState::WebSocketLost { .. })
}

async fn connect(h: &Harness, server: &SyntheticServer) -> (ServerId, Vec<Event>) {
    let id = ServerId::next();
    h.commands
        .send(Command::Connect {
            server_id: id,
            http_base: server.base_url(),
        })
        .unwrap();
    let seen = h.until(|e| is_state(e, open)).await;
    (id, seen)
}

fn listen(h: &Harness, id: ServerId, path: &str) {
    h.commands
        .send(Command::Listen {
            server_id: id,
            path: path.into(),
        })
        .unwrap();
}

fn ignore(h: &Harness, id: ServerId, path: &str) {
    h.commands
        .send(Command::Ignore {
            server_id: id,
            path: path.into(),
        })
        .unwrap();
}

fn set(paths: &[&str]) -> std::collections::HashSet<String> {
    paths.iter().map(|p| (*p).to_owned()).collect()
}

fn value_of(e: &Event, path: &str) -> Option<serde_json::Value> {
    match e {
        Event::ValueChanged {
            path: p,
            value: AttributeReply::Value(v),
            ..
        } if p == path => Some(v.clone()),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn same_port_websocket_goes_live_and_listens_follow_the_commands() {
    let server = same_port_server().await;
    let h = harness();
    let (id, seen) = connect(&h, &server).await;
    assert_eq!(
        states(&seen),
        [
            TransportState::Connecting,
            TransportState::HttpOnly,
            TransportState::WebSocketOpen
        ],
        "open, not live: nothing has arrived yet"
    );

    listen(&h, id, "/a/x");
    listen(&h, id, "/b");
    server
        .ws
        .wait("two listens", |w| w.listens() == set(&["/a/x", "/b"]))
        .await;

    server
        .ws
        .push(Push::Osc("/a/y".into(), vec![OscType::Float(0.9)]));
    server
        .ws
        .push(Push::Osc("/a/x".into(), vec![OscType::Float(0.75)]));
    let seen = h.until(|e| value_of(e, "/a/x").is_some()).await;
    assert_eq!(value_of(seen.last().unwrap(), "/a/x"), Some(json!([0.75])));
    assert_eq!(
        states(&seen),
        [TransportState::WebSocketLive],
        "live with the first value, before it"
    );
    assert!(
        seen.iter().all(|e| value_of(e, "/a/y").is_none()),
        "the server sends only what is listened to"
    );
    let logged = h.until(|e| matches!(e, Event::TrafficLogged(_))).await;
    let Some(Event::TrafficLogged(r)) = logged.last() else {
        panic!()
    };
    assert_eq!(
        (r.direction, r.path.as_str(), r.type_tags.as_str()),
        (Direction::In, "/a/x", "f")
    );

    ignore(&h, id, "/b");
    server
        .ws
        .wait("IGNORE /b", |w| w.listens() == set(&["/a/x"]))
        .await;
    let frames: Vec<serde_json::Value> = server
        .ws
        .received()
        .iter()
        .map(|t| serde_json::from_str(t).unwrap())
        .collect();
    assert_eq!(
        frames.last(),
        Some(&json!({"COMMAND":"IGNORE","DATA":"/b"}))
    );
    assert_eq!(
        frames.iter().filter(|f| f["COMMAND"] == "LISTEN").count(),
        2,
        "one LISTEN per path, never repeated"
    );
}

/// PRD 11: a WebSocket dropping mid session. Reconnected after the first backoff step, every
/// listen sent again, and the tree reloaded once for the changes the socket missed.
#[tokio::test(flavor = "multi_thread")]
async fn drop_mid_session_reconnects_and_listens_again() {
    let server = same_port_server().await;
    let h = harness();
    let (id, _) = connect(&h, &server).await;
    listen(&h, id, "/a/x");
    server
        .ws
        .wait("listen", |w| w.listens() == set(&["/a/x"]))
        .await;

    server.ws.push(Push::Drop);
    let seen = h.until(|e| is_state(e, open)).await;
    let retry = seen
        .iter()
        .find_map(|e| match e {
            Event::TransportState {
                state: TransportState::WebSocketLost { retry_in, .. },
                ..
            } => Some(*retry_in),
            _ => None,
        })
        .unwrap();
    assert!(
        (Duration::from_millis(400)..=Duration::from_millis(500)).contains(&retry),
        "{retry:?}"
    );
    server
        .ws
        .wait("listens re-issued", |w| {
            w.sessions() == 2 && w.listens() == set(&["/a/x"])
        })
        .await;
    h.until(|e| matches!(e, Event::SubtreeLoaded { path, .. } if path == "/"))
        .await;
    server
        .ws
        .push(Push::Osc("/a/x".into(), vec![OscType::Float(0.3)]));
    h.until(|e| value_of(e, "/a/x").is_some()).await;
}

/// A server that takes its OSC port from the system declares another one each time it starts.
/// Reconnected to, it is sent to on the port it declares now, and the port shown is that one.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_restarted_on_another_osc_port_is_sent_to_on_the_new_one() {
    let host_info = |port: u16| format!(r#"{{"NAME":"syn","OSC_PORT":{port}}}"#);
    let before = OscReceiver::bind("127.0.0.1:0").await.unwrap();
    let after = OscReceiver::bind("127.0.0.1:0").await.unwrap();
    let server = SyntheticServer::start_ws("127.0.0.1:0", routes(host_info(before.port())))
        .await
        .unwrap();
    let h = harness();
    let (id, _) = connect(&h, &server).await;

    server
        .ws
        .set_reply("/?HOST_INFO", Reply::json(host_info(after.port())));
    server.ws.push(Push::Drop);
    let seen = h.until(|e| is_state(e, open)).await;
    let declared: Vec<_> = seen
        .iter()
        .filter_map(|e| match e {
            Event::HostInfo { destination, .. } => Some(destination.as_ref().unwrap().port),
            _ => None,
        })
        .collect();
    assert_eq!(declared, [after.port()], "reported before the socket opens");

    h.commands
        .send(Command::SendOsc {
            server_id: id,
            path: OscPath::parse("/a/x").unwrap(),
            signature: TypeSignature::parse("f").unwrap(),
            args: vec![OscType::Float(0.5)],
            refresh_after: false,
        })
        .unwrap();
    let OscPacket::Message(m) = after.recv().await else {
        panic!("a message was sent");
    };
    assert_eq!(m.addr, "/a/x");

    // The same declaration again is not news.
    server.ws.push(Push::Drop);
    let mut seen = h.until(|e| is_state(e, open)).await;
    seen.extend(h.quiet(Duration::from_millis(300)).await);
    assert!(
        !seen.iter().any(|e| matches!(e, Event::HostInfo { .. })),
        "{seen:?}"
    );
}

/// Without a WebSocket nothing tells that the server restarted: Refresh, the tree read again from
/// its root, asks for the `HOST_INFO` too.
#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_from_the_root_reads_the_osc_port_again() {
    let host_info = |port: u16| format!(r#"{{"NAME":"syn","OSC_PORT":{port}}}"#);
    let server = SyntheticServer::start("127.0.0.1:0", routes(host_info(9001)))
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
    h.until(|e| is_state(e, |s| *s == TransportState::HttpOnly))
        .await;

    server
        .ws
        .set_reply("/?HOST_INFO", Reply::json(host_info(9002)));
    h.commands
        .send(Command::RefreshTree {
            server_id: id,
            from_path: "/".into(),
        })
        .unwrap();
    let seen = h.until(|e| matches!(e, Event::HostInfo { .. })).await;
    let Some(Event::HostInfo { destination, .. }) = seen.last() else {
        panic!("a HOST_INFO was read");
    };
    assert_eq!(destination.as_ref().unwrap().port, 9002);
}

/// The same for the WebSocket's own address: retried where the server says it is now.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_restarted_on_another_ws_port_is_reconnected_to_on_the_new_one() {
    let host_info = |port: u16| format!(r#"{{"NAME":"syn","WS_IP":"127.0.0.1","WS_PORT":{port}}}"#);
    let before = SyntheticServer::start_ws("127.0.0.1:0", Vec::new())
        .await
        .unwrap();
    let after = SyntheticServer::start_ws("127.0.0.1:0", Vec::new())
        .await
        .unwrap();
    let server = SyntheticServer::start("127.0.0.1:0", routes(host_info(before.addr.port())))
        .await
        .unwrap();
    let h = harness();
    let (id, _) = connect(&h, &server).await;
    listen(&h, id, "/b");

    server
        .ws
        .set_reply("/?HOST_INFO", Reply::json(host_info(after.addr.port())));
    before.ws.set_accept(false);
    before.ws.push(Push::Drop);
    after
        .ws
        .wait("listen on the new port", |w| w.listens() == set(&["/b"]))
        .await;
}

/// PRD 11: a WebSocket advertised but refusing connections. Retried with a growing delay, no
/// error raised, and open as soon as the server accepts.
#[tokio::test(flavor = "multi_thread")]
async fn advertised_websocket_refusing_is_retried_until_it_accepts() {
    let ws_only = SyntheticServer::start("127.0.0.1:0", Vec::new())
        .await
        .unwrap();
    let host_info = format!(
        r#"{{"NAME":"syn","WS_IP":"127.0.0.1","WS_PORT":{}}}"#,
        ws_only.addr.port()
    );
    let server = SyntheticServer::start("127.0.0.1:0", routes(host_info))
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
    let mut delays = Vec::new();
    let mut seen = Vec::new();
    while delays.len() < 2 {
        seen.extend(h.until(|e| is_state(e, lost)).await);
        if let Some(Event::TransportState {
            state: TransportState::WebSocketLost { retry_in, .. },
            ..
        }) = seen.last()
        {
            delays.push(*retry_in);
        }
    }
    assert!(
        (Duration::from_millis(400)..=Duration::from_millis(500)).contains(&delays[0]),
        "{delays:?}"
    );
    assert!(
        (Duration::from_millis(800)..=Duration::from_millis(1000)).contains(&delays[1]),
        "{delays:?}"
    );
    assert_eq!(server.ws.sessions(), 0, "never tried on the HTTP port");

    listen(&h, id, "/b");
    ws_only.ws.set_accept(true);
    seen.extend(h.until(|e| is_state(e, open)).await);
    ws_only
        .ws
        .wait("listen sent once open", |w| w.listens() == set(&["/b"]))
        .await;
    assert!(
        seen.iter().all(|e| !matches!(e, Event::Error { .. })),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn structure_commands_move_listens_and_read_only_what_is_new() {
    let server = same_port_server().await;
    let h = harness();
    let (id, _) = connect(&h, &server).await;
    listen(&h, id, "/a/x");
    server
        .ws
        .wait("listen", |w| w.listens() == set(&["/a/x"]))
        .await;
    let reloaded = |path: &'static str| move |e: &Event| matches!(e, Event::SubtreeLoaded { path: p, .. } if p == path);

    // A structure change reloads the subtree at the path, not a value.
    server.ws.push(text("PATH_CHANGED", json!("/a")));
    h.until(reloaded("/a")).await;

    // An addition reads the node added, not its parent.
    server.ws.push(text("PATH_ADDED", json!("/a/z")));
    let is_added = |e: &Event| matches!(e, Event::PathAdded { path, .. } if path == "/a/z");
    let seen = h.until(reloaded("/a/z")).await;
    if !seen.iter().any(is_added) {
        h.until(is_added).await;
    }

    // A rename moves the listen: after a reconnection it is sent for the new path.
    server
        .ws
        .push(text("PATH_RENAMED", json!({"OLD": "/a/x", "NEW": "/a/w"})));
    h.until(|e| matches!(e, Event::PathRenamed { old, new, .. } if old == "/a/x" && new == "/a/w"))
        .await;
    server.ws.push(Push::Drop);
    server
        .ws
        .wait("renamed listen", |w| {
            w.sessions() == 2 && w.listens() == set(&["/a/w"])
        })
        .await;

    // A removal drops the listens below it: after a reconnection nothing is listened to.
    server.ws.push(text("PATH_REMOVED", json!("/a")));
    h.until(|e| matches!(e, Event::PathRemoved { path, .. } if path == "/a"))
        .await;
    server.ws.push(Push::Drop);
    server.ws.wait("third session", |w| w.sessions() == 3).await;
    h.until(|e| is_state(e, open)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(server.ws.listens().is_empty(), "{:?}", server.ws.listens());

    // The parent was read for its own PATH_CHANGED only: neither the addition, nor the rename,
    // nor the removal read it. The root is read again at each reconnection.
    let requests = server.ws.requests();
    assert_eq!(server.ws.requests_of("/a"), 1, "{requests:?}");
    assert_eq!(server.ws.requests_of("/a/z"), 1, "{requests:?}");
    let other: Vec<String> = server
        .ws
        .requests()
        .into_iter()
        .filter(|r| !["/", "/?HOST_INFO", "/a", "/a/z"].contains(&r.as_str()))
        .collect();
    assert!(other.is_empty(), "{other:?}");
}

/// A track inserted at the head of 2 240, announced as the REAPER server of PRISM announces it:
/// from the last track to the second, each renamed to the next number, 2 239 renames in one
/// burst. Not one read: reading the parent for each was 2 239 reads of the whole of `/tracks`,
/// which held that server's single HTTP thread for minutes (OSCQuery Inspector 0.7.0).
#[tokio::test(flavor = "multi_thread")]
async fn a_burst_of_renames_in_cascade_reads_nothing() {
    const TRACKS: usize = 2240;
    let server = same_port_server().await;
    let h = harness();
    let _ = connect(&h, &server).await;
    let before = server.ws.requests();
    let renames: Vec<String> = (2..=TRACKS)
        .rev()
        .map(|k| {
            json!({"COMMAND": "PATH_RENAMED", "DATA": {
                "OLD": format!("/tracks/{k}"),
                "NEW": format!("/tracks/{}", k + 1),
            }})
            .to_string()
        })
        .collect();
    server.ws.push(Push::Texts(renames));
    let mut renamed = 0;
    h.until(|e| {
        renamed += usize::from(matches!(e, Event::PathRenamed { .. }));
        renamed == TRACKS - 1
    })
    .await;
    // A read a rename asked for would have gone out by now.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server.ws.requests(), before, "no read");
}

/// A read that a rename crosses while in flight. Asked again meanwhile, it is not started a
/// second time beside it. Its answer, which may predate or follow the rename, is dropped, and
/// the path is read once more when no command has touched it for a second.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_crossed_by_a_rename_is_not_started_again_and_is_read_once_after_it() {
    let host_info = r#"{"NAME":"syn","EXTENSIONS":{"LISTEN":true,"VALUE":true}}"#.to_owned();
    let slow = |body: &str| Reply::After(Duration::from_millis(800), Box::new(Reply::json(body)));
    let server = SyntheticServer::start_ws(
        "127.0.0.1:0",
        vec![
            ("/", Reply::json(TREE)),
            ("/a", slow(SUBTREE_A)),
            ("/?HOST_INFO", Reply::json(host_info)),
        ],
    )
    .await
    .unwrap();
    let h = harness();
    let (id, _) = connect(&h, &server).await;
    let refresh = || {
        h.commands
            .send(Command::RefreshTree {
                server_id: id,
                from_path: "/a".into(),
            })
            .unwrap();
    };
    refresh();
    server
        .ws
        .wait("the read out", |w| w.requests_of("/a") == 1)
        .await;
    refresh();
    let crossed_at = std::time::Instant::now();
    server
        .ws
        .push(text("PATH_RENAMED", json!({"OLD": "/a/x", "NEW": "/a/w"})));
    h.until(|e| matches!(e, Event::SubtreeLoaded { path, .. } if path == "/a"))
        .await;
    let waited = crossed_at.elapsed();
    // One second of quiet after the rename, then a read of 0.8 s.
    assert!(
        waited >= Duration::from_millis(1800),
        "the crossed answer was not dropped: {waited:?}"
    );
    assert_eq!(server.ws.most_in_flight("/a"), 1, "two reads of /a at once");
    let after = h.quiet(Duration::from_millis(1700)).await;
    let loaded = |e: &Event| matches!(e, Event::SubtreeLoaded { .. });
    assert!(!after.iter().any(loaded), "{after:?}");
    assert_eq!(
        server.ws.requests_of("/a"),
        2,
        "the read crossed and the one after it, the request joined adding none"
    );
}

/// A read of the node a rename moves follows the node: what goes out after the quiet is the new
/// path, and nothing is reported for the former one.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_follows_the_node_a_rename_moves() {
    let host_info = r#"{"NAME":"syn","EXTENSIONS":{"LISTEN":true,"VALUE":true}}"#.to_owned();
    let x = r#"{"FULL_PATH":"/a/x","TYPE":"f","ACCESS":3,"VALUE":[0.1]}"#;
    let w = r#"{"FULL_PATH":"/a/w","TYPE":"f","ACCESS":3,"VALUE":[0.1]}"#;
    let server = SyntheticServer::start_ws(
        "127.0.0.1:0",
        vec![
            ("/", Reply::json(TREE)),
            (
                "/a/x",
                Reply::After(Duration::from_millis(300), Box::new(Reply::json(x))),
            ),
            ("/a/w", Reply::json(w)),
            ("/?HOST_INFO", Reply::json(host_info)),
        ],
    )
    .await
    .unwrap();
    let h = harness();
    let (id, _) = connect(&h, &server).await;
    h.commands
        .send(Command::RefreshTree {
            server_id: id,
            from_path: "/a/x".into(),
        })
        .unwrap();
    server
        .ws
        .wait("the read out", |w| w.requests_of("/a/x") == 1)
        .await;
    server
        .ws
        .push(text("PATH_RENAMED", json!({"OLD": "/a/x", "NEW": "/a/w"})));
    let seen = h
        .until(|e| matches!(e, Event::SubtreeLoaded { path, .. } if path == "/a/w"))
        .await;
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, Event::SubtreeLoaded { path, .. } if path == "/a/x")),
        "{seen:?}"
    );
    assert_eq!(
        (server.ws.requests_of("/a/x"), server.ws.requests_of("/a/w")),
        (1, 1)
    );
}

/// A read of a node the server removes while it is in flight: there is nothing left to read,
/// so nothing goes out after the quiet, and no error says the path was not found.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_of_a_node_removed_meanwhile_is_not_made_again() {
    let host_info = r#"{"NAME":"syn","EXTENSIONS":{"LISTEN":true,"VALUE":true}}"#.to_owned();
    let x = r#"{"FULL_PATH":"/a/x","TYPE":"f","ACCESS":3,"VALUE":[0.1]}"#;
    let server = SyntheticServer::start_ws(
        "127.0.0.1:0",
        vec![
            ("/", Reply::json(TREE)),
            (
                "/a/x",
                Reply::After(Duration::from_millis(300), Box::new(Reply::json(x))),
            ),
            ("/?HOST_INFO", Reply::json(host_info)),
        ],
    )
    .await
    .unwrap();
    let h = harness();
    let (id, _) = connect(&h, &server).await;
    h.commands
        .send(Command::RefreshTree {
            server_id: id,
            from_path: "/a/x".into(),
        })
        .unwrap();
    server
        .ws
        .wait("the read out", |w| w.requests_of("/a/x") == 1)
        .await;
    server.ws.push(text("PATH_REMOVED", json!("/a/x")));
    // The answer, then the second of quiet, then room for a read that should not be.
    let after = h.quiet(Duration::from_millis(1800)).await;
    let reported = |e: &Event| matches!(e, Event::SubtreeLoaded { .. } | Event::Error { .. });
    assert!(!after.iter().any(reported), "{after:?}");
    let requests = server.ws.requests();
    assert_eq!(server.ws.requests_of("/a/x"), 1, "{requests:?}");
}

/// No panic path from network input: bad frames are dropped and the session carries on.
#[tokio::test(flavor = "multi_thread")]
async fn hostile_frames_are_dropped_and_the_session_continues() {
    let server = same_port_server().await;
    let h = harness();
    let (id, _) = connect(&h, &server).await;
    listen(&h, id, "/a/x");
    server
        .ws
        .wait("listen", |w| w.listens() == set(&["/a/x"]))
        .await;
    let mut deep = OscPacket::Message(OscMessage {
        addr: "/a/x".into(),
        args: vec![OscType::Float(1.0)],
    });
    for _ in 0..20 {
        deep = OscPacket::Bundle(OscBundle {
            timetag: OscTime {
                seconds: 0,
                fractional: 1,
            },
            content: vec![deep],
        });
    }
    server
        .ws
        .push(Push::Raw(rosc::encoder::encode(&deep).unwrap()));
    server.ws.push(Push::Raw(b"\x00garbage".to_vec()));
    server.ws.push(Push::Text("not json".into()));
    server.ws.push(Push::Text(
        r#"{"COMMAND":"PATH_RENAMED","DATA":"/a"}"#.into(),
    ));
    server.ws.push(Push::Text(r#"{"COMMAND":"HELLO"}"#.into()));
    server
        .ws
        .push(Push::Osc("/a/x".into(), vec![OscType::Float(0.25)]));
    let seen = h.until(|e| value_of(e, "/a/x").is_some()).await;
    assert_eq!(value_of(seen.last().unwrap(), "/a/x"), Some(json!([0.25])));
    assert!(
        seen.iter()
            .all(|e| !is_state(e, lost) && !matches!(e, Event::Error { .. })),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn disconnect_closes_the_websocket_for_good() {
    let server = same_port_server().await;
    let h = harness();
    let (id, _) = connect(&h, &server).await;
    h.commands
        .send(Command::Disconnect { server_id: id })
        .unwrap();
    h.until(|e| is_state(e, |s| *s == TransportState::Disconnected))
        .await;
    let later = h.quiet(Duration::from_millis(1500)).await;
    assert!(later.is_empty(), "{later:?}");
    assert_eq!(server.ws.sessions(), 1, "no reconnection");
}

/// Max 9 accepts the socket and the LISTEN, and never sends anything. A socket that stays silent
/// is open, never live; the first frame from the server makes it live, once per socket.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_socket_is_open_and_becomes_live_only_when_the_server_sends() {
    let server = same_port_server().await;
    let h = harness();
    let (id, _) = connect(&h, &server).await;
    listen(&h, id, "/a/x");
    server
        .ws
        .wait("listen", |w| w.listens() == set(&["/a/x"]))
        .await;
    let silent = h.quiet(Duration::from_millis(1000)).await;
    assert!(
        silent.iter().all(|e| !is_state(e, live)),
        "a listen accepted is not a notification: {silent:?}"
    );

    // A frame that cannot be read proves nothing either.
    server.ws.push(Push::Raw(b"\x00garbage".to_vec()));
    let garbage = h.quiet(Duration::from_millis(300)).await;
    assert!(garbage.iter().all(|e| !is_state(e, live)), "{garbage:?}");

    server
        .ws
        .push(Push::Osc("/a/x".into(), vec![OscType::Float(0.5)]));
    server
        .ws
        .push(Push::Osc("/a/x".into(), vec![OscType::Double(0.6)]));
    let mut seen = h.until(|e| value_of(e, "/a/x") == Some(json!([0.6]))).await;
    seen.extend(h.quiet(Duration::from_millis(200)).await);
    assert_eq!(
        states(&seen),
        [TransportState::WebSocketLive],
        "live once, at the first value"
    );

    // A new socket has proven nothing yet.
    server.ws.push(Push::Drop);
    let seen = h.until(|e| is_state(e, open)).await;
    assert!(seen.iter().all(|e| !is_state(e, live)), "{seen:?}");
    server
        .ws
        .wait("second session listens", |w| {
            w.sessions() == 2 && w.listens() == set(&["/a/x"])
        })
        .await;
    let silent = h.quiet(Duration::from_millis(500)).await;
    assert!(silent.iter().all(|e| !is_state(e, live)), "{silent:?}");
    server.ws.push(Push::Text(
        r#"{"COMMAND":"PATH_CHANGED","DATA":"/a"}"#.into(),
    ));
    h.until(|e| is_state(e, live)).await;
}

/// A server that serves `"WS_IP":""`, as a REAPER server does: the empty field names no host, so
/// it counts as absent and the socket is opened on the HTTP host instead of the unusable
/// `ws://:<port>/`. Without that rule the socket never opens, no `LISTEN` is ever sent, and the
/// server stays on values on refresh only. End to end: the socket opens, the `LISTEN` reaches the
/// server, and a value pushed for that path comes back.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_ws_ip_opens_the_socket_on_the_http_host_and_a_value_comes_back() {
    let host_info =
        r#"{"NAME":"syn","WS_IP":"","EXTENSIONS":{"LISTEN":true,"VALUE":true}}"#.to_owned();
    let server = SyntheticServer::start_ws("127.0.0.1:0", routes(host_info))
        .await
        .unwrap();
    let h = harness();
    let (id, seen) = connect(&h, &server).await;
    assert_eq!(
        states(&seen),
        [
            TransportState::Connecting,
            TransportState::HttpOnly,
            TransportState::WebSocketOpen
        ],
        "the empty WS_IP must not stop the socket from opening"
    );

    listen(&h, id, "/b");
    server
        .ws
        .wait("the LISTEN of /b", |w| w.listens() == set(&["/b"]))
        .await;
    server
        .ws
        .push(Push::Osc("/b".into(), vec![OscType::Int(7)]));
    let seen = h.until(|e| value_of(e, "/b").is_some()).await;
    assert_eq!(value_of(seen.last().unwrap(), "/b"), Some(json!([7])));
    assert_eq!(
        states(&seen),
        [TransportState::WebSocketLive],
        "live with the first value from the server"
    );
}
