# OSCQuery Inspector: Product Requirements Document

Status: v1 spec, locked for implementation. Amended on 2026-10-09 with the human's rulings on the M0 protocol discrepancies, see `docs/protocol-notes.md` section 10. Amended on 2026-10-12 with the human's rulings after M5: "cannot send" in place of "read only" (sections 3, 7.2, 9.6), the user's OSC port (7.2, 9.6, 9.7). Amended on 2026-10-13 for milestone M6: visual system, server list, pinned nodes, presets, traffic direction filter (sections 3, 9, 14, 17). Amended again on 2026-10-13, after the human found Refresh off screen: the toolbar and the narrow window rule (9.1). Then the narrow tree, the pane handles, the discovery line and the about box (9.1). Amended for v0.2.2: the filter path only on ambiguity, Writable only, the folding preset section, the light theme (sections 3, 9.1, 9.2, 9.7, 9.9). Amended after v0.2.2: the check box labelled Writable, the one line threshold at 1060 points (9.1, 9.2). Amended on 2026-11-13: the application renamed OSCQuery Inspector, crate and binary `oscq-inspector` (this header, 6.1). Amended on 2026-11-14: the listener badge counts the peers other than this application; the map's Fit takes the canvas, and a text too small to read is not drawn (9.10). Amended again on 2026-11-14: every server's name drawn and readable, the compact map, what goes first when room is short (9.10). Amended on 2026-11-14 by the human's decision of that day, the map becomes handled: its nodes are dragged and their positions kept, a node is lit with its neighbours, a server is selected from the map, a server carries the name it declares, the layout is computed by forces (sections 3, 9.7, 9.10); this reverses "no node dragging, no saved positions" and "the map keeps no layout, no node position", on purpose. Amended on 2026-11-18: what the Discovered panel may claim about the network, and the mark of a server no longer advertised (9.6). Amended on 2026-11-19 by the human's decision of that day: the preset slots take the gestures of Max's `preset` object, a slot can be emptied, and a filled slot says what it holds (9.9). Amended on 2026-11-23 by the human's decisions of that day: a stale discovered server can be removed (9.1); the File menu, the one place a file is written or read, with native dialogs, the project file, and the exports and imports (9.11), which replaces the export buttons of the panes and tabs and reverses "no file dialog"; the manual list holds 64 entries (8). Amended on 2026-12-22 by the human's decision of that day: a tree is read up to 1 GiB, a limit the config sets (7.1, 9.7).
Audience: the engineer (human or agent) implementing the app from scratch.
Name: OSCQuery Inspector, since 2026-11-13. Crate and binary `oscq-inspector`, app display name "OSCQuery Inspector". Two things keep the name the application had before, so that an installed copy stays the same application to its system: the macOS bundle identifier, and the folder of the config file (9.7); the reason is in `docs/decisions.md`, 2026-10-14 and 2026-11-13. The repository, public since 2026-10-12, is `gluon/oscq-inspector`: renamed from `gluon/void-oscq`, which `git remote` confirms, and GitHub redirects the old URLs. Whether the crate name `oscq-inspector` is free on crates.io has not been checked; every crate is `publish = false`, verify before any publication.

Read this whole document before writing code. Everything marked LOCKED is a decision, not a suggestion. Everything marked VERIFY must be checked against a primary source before you rely on it, and the result written into `docs/protocol-notes.md`.

---

## 1. Problem

OSCQuery lets an application publish its OSC address space as JSON over HTTP, so other tools can discover and drive it with no manual setup. The reference client, Vidvox OSCQuery Browser, is macOS only, Cocoa, and deliberately one way: it sends OSC and never observes the remote state. Its tree widget also degrades on large address spaces, which is exactly what the interesting servers (VDMX, ossia, large Max patches) publish.

There is no portable, fast client that both browses an address space and lets you drive it while seeing the truth of what the remote side is doing.

## 2. Goals

1. One native app, same behaviour on macOS, Windows and Linux.
2. Discover OSCQuery servers on the LAN, and accept a manual host and port.
3. Render the full address space, including trees of several thousand nodes, with no visible lag.
4. Show each node's real current value, and keep it live when the server supports the WebSocket part of the protocol.
5. Let the user edit values with a widget appropriate to the declared type and range, and send the resulting OSC immediately.
6. Show raw JSON and a timestamped OSC traffic log, for debugging other people's implementations.
7. Ship as a single self contained binary per platform, started from CI.
8. Show who is connected to each server and which addresses each of those peers listens to, wherever the server publishes it, so that a setup of several devices can be read at a glance and a parameter can be told connected from unconnected.

## 3. Non goals for v1

Do not build these. They are listed so that the temptation is answered once.

- No layout editor, no user designed control surfaces, no widget scripting. Open Stage Control already exists and does that well. This app renders the server's namespace, it does not invent a UI on top of it.
- No MIDI of any kind.
- No OSCQuery server mode. The app is a client. Publishing an address space is what Vidvox OSCQuery Helper does.
- No mobile or tablet build, no web UI, no remote control of this app by another app.
- No theming system beyond one dark theme and one light theme, following the OS setting by default, either one forceable.
- No session persistence beyond the small set described in section 9.7. Pinned nodes (9.8) and the sixteen preset slots (9.9) are in scope since M6; nothing beyond them.
- No widget layout editor, no mapping or controller building. Hiding read only nodes, kept in reserve at M6, is in scope since v0.2.2 (9.2). The peers map of 9.10 reads what servers publish about their own connections; it never creates, alters or removes a connection between two servers, and there is no routing editor. Its drawing, not its content, is handled since the human's decision of 2026-11-14: a node can be moved by hand and keeps its place (9.7, 9.10); that arranges what is drawn, and edits nothing a server published.
- No plugin system, no embedded scripting language, no automation or sequencing.
- No code signing or notarisation in v1. The CI produced unsigned artifacts up to 0.5.1. Since the human's decision of 2026-11-22, the macOS `.app` of a tag is signed with a Developer ID and notarised (13); the Windows `.exe` stays unsigned.
- No OSC sending to a server whose `HOST_INFO` declares `OSC_TRANSPORT` `TCP`. The proposal defines no OSC over TCP framing. Its nodes keep the access the server declares; the writable ones say "cannot send", with the reason displayed. They are never shown as read only.

Anything that smells like "while we are here, we could also" is out of scope until v1 ships and is used in anger.

## 4. Reference material

- OSCQuery proposal and specification: https://github.com/Vidvox/OSCQueryProposal. This is the normative source. Fetch it in M0 and keep a copy of the relevant parts in `docs/protocol-notes.md`.
- Vidvox OSCQuery Browser documentation, the app this replaces and must at least equal: https://docs.vidvox.net/oscquery-browser/
- Vidvox OSCQuery Helper, used as a test server: https://docs.vidvox.net/oscquery-helper/
- VVOSCQueryProtocol, the reference Objective C implementation, useful when the written spec is ambiguous: https://github.com/Vidvox/VVOSCQueryProtocol
- ossia, a second independent implementation to test interoperability against: https://ossia.io
- Open Stage Control, reference for control widget ergonomics only, explicitly not an architectural model: https://framagit.org/jean-emmanuel/open-stage-control
- The `PEERS` and `CLIENT_NAME` extension, drafted and implemented outside this repository, is the source of 7.6 and 9.10. It is an extension, not part of the proposal: a server that does not declare it is not at fault, and the application works without it.

Precedence on protocol questions: the proposal wins. Where the proposal contradicts itself, VVOSCQueryProtocol wins. The answers, with sources, live in `docs/protocol-notes.md`.

## 5. Stack, LOCKED

| Concern | Choice | Why |
| --- | --- | --- |
| Language | Rust, stable toolchain, edition 2024 | One binary, no runtime to install, predictable latency, same code on three platforms |
| GUI | `eframe` / `egui` | Immediate mode, no webview, trivial cross compilation, built in virtualised list primitives |
| Async runtime | `tokio`, multi thread, confined to the network layer | HTTP, WebSocket and timers in one place |
| HTTP client | `reqwest` with `rustls` TLS backend | No OpenSSL dependency on any platform. OSCQuery is plain HTTP but the TLS free build must still link cleanly |
| WebSocket | `tokio-tungstenite` with `rustls` | Text frames for commands, binary frames for OSC packets |
| OSC encode and decode | `rosc` | Mature, no unsafe, covers bundles and all common type tags |
| mDNS and DNS-SD | `mdns-sd`, pure Rust | Identical on all three platforms, no Avahi or Bonjour SDK to link, no system daemon requirement |
| JSON | `serde` and `serde_json` | Address space documents are deserialised into typed structs, never walked as untyped values in UI code |
| Logging | `tracing` with `tracing-subscriber`, env filter | Needed to debug other people's servers |
| Error type | `thiserror` in library crates, `anyhow` at the binary boundary | Library errors are matched on, application errors are reported |
| Fuzzy matching | `nucleo-matcher` | Path search over thousands of nodes must stay interactive |
| Channels, both directions | `flume` | One channel crate for the whole project, see 6.2: non blocking drain on the UI thread, `recv_async` on the network side. The channel `mdns-sd` already returns, so discovery needs no bridge thread |
| URLs | `url` | Typed HTTP and WebSocket addresses, the same crate `reqwest` re-exports |
| File dialogs | `rfd` | The system's own open and save dialogs, asked for without blocking the UI thread (9.11) |

Do not add a dependency that is not in this table without recording the reason in `docs/decisions.md`. In particular: no `egui` widget mega crates, no ORM, no actor framework, no config framework. 

Pin exact versions at implementation time with `cargo add`, then commit `Cargo.lock`. The versions are not written here on purpose, because a stale version number in a PRD is worse than none.

Minimum supported platforms: macOS 12 on aarch64 and x86_64, Windows 10 on x86_64, Linux on x86_64 with glibc 2.31 or newer, X11 and Wayland.

## 6. Architecture, LOCKED

### 6.1 Crate layout

A Cargo workspace with three crates. This split exists so the protocol can be tested without a GUI, and so that a future headless tool can reuse it.

```
oscq-inspector/
  Cargo.toml              workspace
  crates/
    oscq-core/            protocol: types, HTTP client, WebSocket client, OSC send
    oscq-discovery/       mDNS browsing behind a trait, plus manual entry
    oscq-inspector/       the eframe application, UI only
  tests/
    fixtures/             captured JSON documents from real servers
  docs/
    protocol-notes.md
    decisions.md
```

`oscq-core` and `oscq-discovery` must not depend on `egui` or `eframe`. If a UI concern leaks into them, the split has failed.

`oscq-discovery` depends on `oscq-core` for shared types. Never the reverse. `oscq-inspector` depends on both.

### 6.2 Threading model

Three kinds of thread, with explicit boundaries.

1. The UI thread, owned by `eframe`. It never blocks, never performs I/O, never calls `block_on`. It owns the entire `AppState`.
2. One `tokio` multi thread runtime, spawned at startup, owning every HTTP request, every WebSocket connection, and the UDP socket used to send OSC.
3. The `mdns-sd` daemon, which manages its own thread and hands back a receiver.

Communication is message passing in both directions, no shared locks on application state:

- UI to network: `flume::Sender<Command>`, from an unbounded channel. The network side receives with `recv_async` inside the `tokio` runtime.
- Network to UI: `flume::Sender<Event>`, drained at the top of every frame in a non blocking loop with a bounded iteration count so a flood cannot starve rendering.
- Any event that mutates visible state calls `egui::Context::request_repaint()`.

When idle the app must not repaint. Continuous repaint is a bug, not a default.

### 6.3 Command and event vocabulary

This is the contract between the two halves. Extend it deliberately, do not bypass it.

```rust
enum Command {
    StartDiscovery,
    StopDiscovery,
    Connect { server_id: ServerId, http_base: Url },
    Disconnect { server_id: ServerId },
    RefreshTree { server_id: ServerId, from_path: OscPath },
    RefreshValue { server_id: ServerId, path: OscPath },
    Listen { server_id: ServerId, path: OscPath },
    Ignore { server_id: ServerId, path: OscPath },
    SendOsc { server_id: ServerId, path: OscPath, args: Vec<OscType> },
}

enum Event {
    ServerFound(DiscoveredServer),
    ServerChanged(DiscoveredServer),
    ServerStale(DiscoveredServer),
    HostInfo { server_id: ServerId, info: HostInfo },
    TreeLoaded { server_id: ServerId, root: Node },
    SubtreeLoaded { server_id: ServerId, path: OscPath, node: Node },
    ValueChanged { server_id: ServerId, path: OscPath, value: Vec<OscType> },
    PathAdded { server_id: ServerId, path: OscPath },
    PathRemoved { server_id: ServerId, path: OscPath },
    PathRenamed { server_id: ServerId, old: OscPath, new: OscPath },
    TransportState { server_id: ServerId, state: TransportState },
    TrafficLogged(TrafficRecord),
    Error { server_id: Option<ServerId>, error: UserFacingError },
}
```

`ServerId` is an opaque internal identifier, stable for the lifetime of a connection, never a user visible string and never the mDNS instance name.

The three server events mirror what `oscq-discovery` emits, `Found`, `Changed` and `Stale`, each with a full snapshot of the server. Discovery never removes a server: when its advertisement goes away, or a liveness check fails, the entry is marked stale through the `stale` flag it carries, kept so the user can retry, and revived with the same `ServerId` if the server is seen again.

## 7. Protocol implementation

VERIFY every attribute spelling, every query parameter and every WebSocket command name against the proposal repository in M0 before writing the deserialiser. The list below is the implementation target. It was amended after M0 to follow the proposal, and VVOSCQueryProtocol where the proposal contradicts itself. Any further disagreement found must be written into `docs/protocol-notes.md`.

### 7.1 Address space document

A GET on a path returns a JSON object describing that node. Expected keys:

- `FULL_PATH`: the OSC path of this node. Required.
- `CONTENTS`: object mapping child name to child node object. Present on containers. A node without `CONTENTS` is a method.
- `TYPE`: OSC type tag string, for example `f`, `ff`, `ffff`, `s`, `T`, `i[ff]i`. Present on methods that take or hold a value, may be omitted on a method that takes none.
- `VALUE`: current values, one entry per argument, see per argument attributes below.
- `RANGE`: one entry per argument, each optionally carrying `MIN`, `MAX`, `VALS`.
- `ACCESS`: bit mask. 0 no value, 1 read only, 2 write only, 3 read and write.
- `DESCRIPTION`, `TAGS`, `EXTENDED_TYPE`, `UNIT`, `CRITICAL`, `CLIPMODE`, `OVERLOADS`: optional, display or behaviour hints.

Per argument attributes are `VALUE`, `RANGE`, `EXTENDED_TYPE`, `UNIT` and `CLIPMODE`. Each accepts every shape the proposal allows, and each shape is covered by a fixture:

- a JSON array with one entry per top level argument of `TYPE`;
- nested arrays, where `TYPE` groups arguments with `[` and `]`, for example `TYPE` `i[ff]i` with `VALUE` `[100, [1.0, 1.0], 100]`;
- `null` in place of any entry that has no value for that attribute;
- a single non array value standing for every entry, allowed when all entries are equal.

Deserialise into a typed `Node` struct with `Option` fields. Unknown keys are preserved verbatim in a `serde_json::Map` so the raw JSON view stays faithful and so forward compatibility costs nothing. Never panic on a missing optional attribute. A server that omits `ACCESS` is common: write is then allowed, and read is allowed only if `VALUE` is listed as `true` in `HOST_INFO` `EXTENSIONS`.

Implementation requirements:

- Parse `TYPE` into a tree of argument types, including the OSC tags that carry no payload (`T`, `F`, `N`, `I`) and the `[` `]` array groups. A node without `CONTENTS` is a method, even if it has no `TYPE`.
- `r` is a colour on its own, its `VALUE` is a `#RRGGBBAA` string. `EXTENDED_TYPE` colour names are accepted in both spellings found in the proposal, `color.rgb.*` and `color.rgba.*`.
- `CLIPMODE` is descriptive: it says how the server clips. It is displayed, never acted upon.
- `VALUE` length may disagree with `TYPE` length in the wild. Render what is there, log a warning once per path, do not drop the node.
- Treat the document as untrusted input. A malformed or hostile JSON body must produce an error event, never a panic and never an unbounded allocation. Cap a document at 1 GiB by default, a limit the config sets (`max_tree_bytes`, 9.7): the human's decision of 2026-12-22, which replaces a cap of 64 MB on every body. The reply to a query, which does not grow with the tree, keeps a cap of 64 MiB.

### 7.2 Host info

A GET with the `HOST_INFO` query parameter returns the server's transport details: a display name, the OSC IP and port, the OSC transport (UDP or TCP), the WebSocket IP and port when supported, and an `EXTENSIONS` object advertising which optional features exist.

The path is irrelevant to the proposal, the app queries the root.

The OSC destination for every message sent by this app comes from `HOST_INFO`, not from the mDNS record. Getting this wrong is the single most common bug in OSCQuery clients: the HTTP server and the OSC receiver are frequently on different ports.

Defaults defined by the proposal, applied when a key is absent:

- `OSC_IP` absent: the HTTP host.
- `OSC_PORT` absent: the HTTP port. The inference can be wrong, the server having no way to say so: Max 9 serves OSCQuery on 30339 and receives OSC on 30338 (`docs/protocol-notes.md` section 12). The user can then set the OSC port for that server; it is kept in the config (9.7), and no later inference replaces it. A port advertised in `HOST_INFO` always wins over a port the user set earlier: the user's port fills a silence of the server, it does not contradict a declaration. The UI shows whether the OSC port was advertised in `HOST_INFO`, inferred from the HTTP port, or set by the user.
- `OSC_TRANSPORT` absent: `UDP`. When it is `TCP`, nothing is sent in v1: the affected nodes keep their declared access, and the writable ones say "cannot send" and why.
- `WS_IP` and `WS_PORT` absent: the HTTP host and port, see 7.4.

If the `HOST_INFO` request itself fails, the server is browsable but not controllable. Say so in the UI and disable the editing widgets.

### 7.3 Partial queries

A GET on a sub path with an attribute query parameter returns just that attribute, for example `/layer1/opacity?VALUE` returns `{"VALUE": [0.82]}`. Use this for single value refresh. Never re-fetch the whole tree to refresh one value.

HTTP 200 and 204 are both success. 200 with an empty object means the attribute is unsupported or absent for that node. 204 means the request is valid but no content is available, for example `VALUE` on a node that is not readable. Neither is an error.

### 7.4 WebSocket

The proposal has no flag advertising WebSocket support. When `HOST_INFO` gives `WS_IP` or `WS_PORT`, open one connection per server to that address and port. When it gives neither, attempt one connection on the HTTP host and port. If that single attempt fails, fall back silently to refresh only mode: no error is raised, and the status bar shows refresh only as required by 9.6.

- Text frames carry JSON commands. Client to server: a `COMMAND` of `LISTEN` or `IGNORE` with `DATA` set to the path. Server to client: `PATH_CHANGED`, `PATH_ADDED`, `PATH_REMOVED` with `DATA` set to the path, and `PATH_RENAMED` with `DATA` set to an object `{"OLD": path, "NEW": path}`.
- Binary frames carry raw OSC packets, one packet per frame. Decode incoming ones with `rosc` and treat them as value updates for the matching path. Value updates arrive this way, after `LISTEN`, and in no other way.
- `PATH_CHANGED` signals a structure change, not a value change. Reload the subtree at the received path, including all its descendants. Servers may coalesce several changes into one `PATH_CHANGED` on a common ancestor.
- On `PATH_ADDED` or `PATH_REMOVED`, re-fetch the parent container's subtree, not the whole tree.
- On `PATH_RENAMED`, move local state, including active listens, from `OLD` to `NEW`.
- Reconnect with exponential backoff starting at 500 ms, capped at 15 s, with jitter. Re-issue every active `LISTEN` after a reconnect. Show the transport state in the UI.

LISTEN discipline matters. `LISTEN` is not recursive: listening to `/foo` does not deliver `/foo/bar`. Send one `LISTEN` per visible or pinned method, none for containers, and send `IGNORE` when the method leaves. A client that listens to three thousand nodes is a client that nobody will run twice.

If the server has no WebSocket, the app still works: values are fetched on expand, on explicit refresh, and after each send. The difference must be visible in the UI, not silent.

### 7.5 Sending OSC

Default transport UDP, destination taken from `HOST_INFO`. Encode with `rosc`, respecting the node's declared `TYPE`. Coerce the user's input to the declared types before sending, never send a float where the node declared an int.

`T` and `F` are interchangeable on send, as the proposal allows.

Widgets clamp on `RANGE` only, and show the clamped value. `CLIPMODE` is displayed, never acted upon.

UDP is the default transport for sending. OSC over the WebSocket is opt in, per server, from the server panel, because the proposal does not require servers to accept OSC from clients over the socket. The active transport is always visible.

Every sent and received message is appended to the traffic log, with a monotonic timestamp, direction, path and arguments.

### 7.6 Peers, an extension

The proposal has no way to ask a server who is connected to it. The `PEERS` and `CLIENT_NAME` extension (section 4) fills that hole, and this application is its client. Everything in this section is conditional on the server declaring it.

**Declaration.** A server declares in `HOST_INFO`:

```json
"EXTENSIONS": { "PEERS": true, "CLIENT_NAME": true }
```

Never send `CLIENT_NAME` to a server that does not declare it, and never query `?PEERS` on one. A server that declares neither is a normal server, not a broken one.

**`CLIENT_NAME`.** On opening the WebSocket to a server that declares it, send once `{"COMMAND": "CLIENT_NAME", "DATA": "<name>"}`, the name being this application's own, so that the server and every other client can tell this application apart from the rest. Re-send it after each reconnection.

**`?PEERS`.** `GET /?PEERS` at the root only. The reply holds two lists:

- `CLIENTS`, one entry per open WebSocket connection on that server, each with `IP` and `PORT`, optionally `NAME` from `CLIENT_NAME`, `OSC_PORT` and `SENDER_PORT` from `START_OSC_STREAMING`, `LISTEN`, the list of addresses that client listens to, and `PACKETS`, the number of values received from it.
- `SENDERS`, UDP sources not matched to any WebSocket client, each with `IP`, `PORT`, `PACKETS` and `LAST_MS`, the milliseconds since its last packet. The list is bounded by the server.

A field the server cannot fill is absent. An absent field is absent in the interface too, never a zero, never a dash standing in for a value nobody published.

**Reading.** Query `?PEERS` on a server when its tab is opened, on explicit refresh, and, while the map of 9.10 is the visible tab, on a timer whose default is 2000 ms. Never on a timer when the map is not visible, which is what keeps the idle budget of section 10. The extension has no change notification yet, so this polling is stated in the interface, with the age of the last reading, and is never presented as live.

**Identity.** Matching a `CLIENTS` entry back to a discovered server is done on `NAME` first, then, failing that, on `IP` alone, never on `PORT`, which is ephemeral on the client side. Two discovered servers sharing one `NAME` make the match ambiguous: the edge is drawn as ambiguous and says so. The application does not guess, and it does not invent a device identity the protocol does not carry.

A server reporting a client whose `NAME` is its own name is reporting a connection to itself. It is drawn, as a loop on that one node. Dropping it would hide a real connection.

## 8. Discovery

### 8.1 Strategy, LOCKED

Browse for `_oscjson._tcp.local.` with `mdns-sd`. VERIFY the service type string against the proposal in M0. `mdns-sd` requires the `.local.` suffix, the proposal writes `_oscjson._tcp.`. Also browse `_osc._udp.local.`, a product choice and not a requirement of the proposal, and show those as "OSC only, no query support", greyed out and not connectable, because knowing that a device is there but silent is useful information.

Behind a trait:

```rust
pub trait Discovery: Send {
    fn start(&mut self) -> Result<flume::Receiver<DiscoveryEvent>>;
    fn stop(&mut self);
}
```

One implementation in v1, `MdnsSdDiscovery`. The trait exists so that a native backend can be added later if a platform misbehaves, not because a second backend is planned.

### 8.2 Practical requirements

These are the things that make mDNS work in a real venue, and each one must be handled:

- Multiple network interfaces. Resolve every advertised address, prefer IPv4, skip loopback and the common Docker bridge range, and keep the others as fallbacks rather than discarding them.
- Services that vanish without a goodbye packet. Mark a server stale rather than deleting it instantly, and let the user retry.
- Duplicate advertisements for one logical server across interfaces. Deduplicate by host and port, not by instance name.
- Manual entry of `host:port`, always available, with the last 64 entries remembered. This is the escape hatch for VPNs, routed subnets and firewalled labs, and it must never be buried in a menu.
- On Windows, service removal events may not arrive. Fall back to a periodic liveness check of known servers.
- Never block the UI on discovery. An empty list after two seconds shows a hint, not a spinner forever.

## 9. User interface

One window. No modal dialogs except the manual connection entry and the about box.

### 9.1 Layout

```
+--------------+---------------------------------------------+-------------+
| DISCOVERED   | Tree JSON Traffic  Refresh  [filter /] [root] | PINNED      |
|  . Helper    +---------------------------------------------+  master 0.5 |
| MANUAL       | name            | control           |  meta |  opacity    |
|  . Max     x | - composition   |                   |       |             |
|              | | master        | [====|====] 0.500 | f  rw | PRESETS     |
| [+ manual]   | | clear         | [ send ]          | I   w | 01 02 03 04 |
|              | - layer1        |                   |       | 05 06 07 08 |
| OSC PORT     | | opacity       | [=======|=] 0.820 | f  rw | ...         |
|  30338 [Set] |                                             |             |
+--------------+---------------------------------------------+-------------+
| state | server | transport | nodes | message                              |
+--------------------------------------------------------------------------+
```

Left, the server pane: discovered servers, then manual entries, two groups apart, each server with a status dot (discovered, connecting, connected, websocket live, stale, error). A manual entry has a remove button, and so does a discovered server once stale; a live discovered one has none, since it is still advertised. Removing a manual entry drops its saved OSC port; removing a stale discovered server keeps its settings, which are keyed by host and port, and it comes back if it is advertised again. When any discovered server is stale, `Clear stale` removes them all at once. The list exports and imports through the File menu (9.11). Below the list, the OSC destination of the selected server and, when its port is not advertised, the OSC port field (7.2). With no server found, it says since when it has been searching, as a time of day: a running count would repaint the window at rest. Then `+ manual`, the theme, the File menu (9.11) and the about box: the name, the version, Julien Bayle, Structure Void, the license, and a link to the repository, sober, imitating no system window. On macOS the application menu's About item opens the same box. Multiple servers may be connected at once; the centre shows the selected one.

Centre: a toolbar over the address space: three tabs and no more, Refresh, Writable (9.2), then the filter and the root box sharing what the line has left. With a server that never notifies, Refresh is the only way to read a value again. On a wide window, 1060 points or more, the side panes keep their width, the centre takes the rest and the toolbar holds on one line; the two fields go to a line of their own, together, only when the line leaves them less than their least widths.

Right: the pinned nodes (9.8) and the presets (9.9), visible whatever the tab and whatever the tree shows.

Bottom: the status bar, one line in fixed zones: connection state, server, transport (OSC destination, values live or on refresh only), node count, then the last error or note. Each zone is short; the details are on hover.

Narrow windows: whatever the window width, down to its 640 px minimum, and however the side panes were dragged, no control of the toolbar, the server pane, the right pane or the status bar leaves the screen. The toolbar wraps onto further lines; the server pane narrows first, down to 128 px, then the right pane, down to 288 px; the centre keeps at least 224 px; the status bar zones narrow together, their text cut and whole on hover. On a narrow tree the name gives way first, then the metadata, down to the access flags alone, then the name again: the widget is the tool and keeps its width, the name gives its full path on hover. A pane's handle stops dead at its limits, and the pane follows it whole.

Visual system, applied everywhere:

- A 4 px base grid. Every size, margin and gap is a multiple of 4 px: rows 24 px, tree indentation 16 px per level, gaps between groups 16 px, inside a group 4 or 8 px.
- One type scale: 11, 13 and 15 px for the interface, 12 px monospace for data. Data, meaning paths, values, type tags, access flags, traffic and JSON, is monospace; the interface around it is proportional. Since the human's decision of 2026-11-17 the typefaces are named: Space Grotesk for the interface, Space Mono for data, both under the SIL Open Font License and compiled into the binary, so that a window looks the same on the three systems. Their license texts ship with every release and `ci/check-licenses.sh` checks each against the family and the copyright its font file declares. Space Grotesk is about a tenth wider than the font before it at one size, measured, which is a thing to remember of any box whose width is fixed.
- Groups are told apart by space, not by rules. Elements that belong together sit close: a node's name is next to its control, not at the far side of the window.
- The theme follows the OS by default; dark or light can be forced; the choice is kept (9.7). The light theme is toned so that its hierarchy reads as the dark one's: each control stands out from the panel, and text from its ground, at least as much as in the dark theme.
- Since the human's decision of 2026-11-17, which reverses "the dark theme, which is egui's own": both themes are this repository's own, built from one palette of the Structure Void design system through `style::visuals_of`. The dark palette is a black ground, `#000000`, with `#0A0A0A` raised, `#111111` for a control's own surface, `#1A1A1A` under the pointer, borders `#222222` and `#333333`, and text `#FFFFFF`, `#BBBBBB` and `#999999`, `#666666` for what is disabled. The light theme is the same system inverted; its greys are not the dark ones subtracted from white, each being chosen so that the five measures of the rule above hold, which `the_light_theme_contrasts_as_the_dark_one_does` checks.
- One signal colour, `#FF7A1A`, in both themes, for what is live or wants attention and for nothing else: a live connection, a value pushed, a listener count, a failure, which also says in words what it is. Everything merely observed is grey, which is law 1 drawn rather than written. No second colour anywhere, the map's edges and the JSON tab included.
- Square corners everywhere, no shadow, borders of one hairline. A selection in a list inverts, the ground taking the ink and the ink the ground; the selected row of the tree instead keeps its text on the control surface with a 2 px bar of the brightest ink down its left edge. Sliders are a 2 px track with a 2 px vertical thumb; toggles are square. `both_themes_are_square_flat_and_of_one_signal_colour` checks the whole of this paragraph.
- A toolbar a tab draws for itself is a toolbar: the rule above on narrow windows holds for it, and it wraps as the tab bar's own does (`every_control_a_tab_draws_for_itself_stays_on_screen`).

### 9.2 Tree tab

- Virtualised rendering. Only visible rows are laid out, using `egui`'s row range primitives. Expanding a container with five thousand children must not stall a frame.
- Lazy loading. Fetch a subtree when its container is first expanded, not at connection time, unless the whole document arrived in the root GET, which is the common case. Handle both.
- Per row, three strict columns. Name: the leaf name, indented 16 px per level, with thin vertical guides for each ancestor level. Control: the editing widget, which carries the value; a node with no widget shows its value as text in the same column; every control starts on one vertical line whatever its type. Metadata, right aligned and quiet: a "sent" mark while a sent value is unconfirmed (9.6), the type tags and the access flags. One value per row: no value text beside a widget. Full path on hover.
- Right click on a row: copy its full path, pin or unpin it (9.8).
- A path prefix box at the top of the pane that reroots the display at any container, matching the reference app's behaviour.
- Fuzzy filter over full paths, matching live, with matched characters highlighted. Filtering must never trigger a network request. A hit shows its name, and only when another hit carries the same name in another container, the path of its own container after it, cut from the left when the column is short, so that the nearest containers, which tell those hits apart, stay in sight; otherwise the name takes the whole column. The full path on hover.
- Writable, a check box in the toolbar: the tree, and the filter's hits, leave out the methods that cannot be written and the containers whose children are all left out; a container whose children are not loaded stays. The status bar says how many nodes are hidden. Pinned nodes stay in their panel whatever their access. The setting is kept (9.7).
- Keyboard: arrows to move, right and left to expand and collapse, enter to focus the widget, escape to leave it, `/` to focus the filter, `cmd/ctrl+c` to copy the full path.

### 9.3 Editing widgets by type

Chosen from `TYPE`, `RANGE` and `EXTENDED_TYPE`:

| Declared | Widget |
| --- | --- |
| `f` or `d` with MIN and MAX | horizontal slider, with a numeric field for exact entry |
| `f` or `d` without range | drag value, fine with modifier held |
| `i` or `h` with MIN and MAX | integer slider |
| `i` with `VALS` | dropdown |
| `s` with `VALS` | dropdown |
| `s` free | single line text field, commit on enter |
| `T` and `F` | toggle |
| `I` (impulse) or `N` (nil) | momentary button |
| `r`, without any `EXTENDED_TYPE` | colour picker |
| `ffff` named as a colour by `EXTENDED_TYPE`, `color.rgb.*` or `color.rgba.*` | colour picker |
| `ff` or `fff` | grouped drag values on one row |
| anything else | read only display of the value, plus a raw argument entry field |

The widget carries the value: no separate value readout beside it. Write only nodes show the widget holding the last value sent, marked "sent" in the metadata column. Read only nodes show the value with no widget. Never show an editable widget that cannot send. Widgets clamp on `RANGE` only, never on `CLIPMODE`.

Sending policy: continuous widgets send while dragging, rate limited to one message per 8 ms per path, with the final value always sent on release. Text and numeric fields send on commit.

### 9.4 JSON tab

The raw document for the currently selected subtree, syntax coloured, with a copy button; the document is saved to a file from the File menu (9.11). This is a debugging tool for people implementing servers, so it shows exactly what arrived, not a re-serialisation of the parsed model. The text is laid out off the UI thread (6.2): until it is ready the tab says so, and never shows the text of another node in its place.

### 9.5 Traffic tab

A timestamped log of OSC in and out for the selected server. Columns: time, direction, path, type tags, arguments. A filter box on text, a direction filter (all, in, out), a pause button and a clear button; the log is exported from the File menu (9.11). Bounded ring buffer of 10000 entries, oldest dropped. A preset recall (9.9) is one entry, a block naming the slot and the number of messages, which opens to show each message.

### 9.6 Feedback and honesty

The UI must never imply state it has not observed. Specifically:

- A value that was sent but not confirmed by the server is drawn differently from a value the server reported.
- A server without WebSocket support shows "values on refresh only" in the status bar. No silent polling.
- The OSC destination shows whether its port was advertised in `HOST_INFO`, inferred from the HTTP port, or set by the user.
- A node keeps the access its server declares, whatever the connection. A writable node nothing can be sent to, because of `OSC_TRANSPORT` `TCP`, a connection that is not up or any other reason, says "cannot send", with the reason. "read only" on a writable node misstates its access and is never shown.
- Errors appear in a status line with the failing path and the reason, not as a generic toast.
- The Discovered panel says nothing about what is on the network until something has answered from it. A send the system accepts is not an answer: while the system refuses the queries it says so, with where to allow them; while they go out unanswered it says that, with where to look if a server is running; and only once something has answered may it say that none was found. A server advertised at a loopback address, on a loopback interface, is not such an answer, because a system that is keeping this application off the local network still delivers those.
- A server no longer advertised stays in the list, so that it can be selected and retried, and is drawn so that it cannot be read as a live one: hollow where a server pushing values is filled.

### 9.7 Persistence

A single config file in the OS standard config directory, written atomically on change. It contains: window size and position, manual server entries, last selected server, theme preference, pinned paths per server (`pinned_paths`, 9.8), the OSC ports set by the user per server (`osc_ports`, 7.2), the sixteen preset slots (`presets`, 9.9), whether the tree shows writable nodes only (`hide_read_only`, 9.2), whether the preset section is open (`presets_open`, 9.9), the peers poll interval in milliseconds (`peers_poll_ms`, 9.10, default 2000), the positions of the map's nodes moved by hand (`map_positions`, 9.10), and the largest tree read, in bytes (`max_tree_bytes`, 7.1, default 1 GiB, which 0 also means). Nothing else. No database. Since the human's decision of 2026-11-14, which reverses "the map keeps no layout, no node position and no history": the map keeps the positions set by hand of the nodes whose identity outlives a connection, a server by its address, this application, a client by its name and address, as fractions of the map's frame, at most 256, the least recently moved dropped first. It keeps no computed layout and no history.

### 9.8 Pinned nodes

The working surface. A node is pinned or unpinned from the tree, by right click, and unpinned from the panel, by the button at the end of its row or by right click. Pinned nodes of the selected server are listed in a panel of their own, with the same name, control and metadata columns as the tree, the name being the full path, and stay visible whatever the tree shows: collapsed containers, a filter, another root, another tab. The set is kept per server `host:port` in the config. Pinned methods are listened to (7.4) as visible rows are. A pinned path the server does not publish is listed as absent, not dropped.

### 9.9 Presets

Sixteen slots, for debugging, not for performance: one gesture captures, one recalls, no confirmation. The section is folded to its header until opened, the pinned panel taking the room; open or folded, it stays so (9.7).

Since the human's decision of 2026-11-17, which reverses "each slot names its two actions, **Recall** and **Capture**", and a tinted ground: a slot is a square carrying its number, four to a row. A slot holding values has a border of the brightest ink on the control surface; the slot last recalled is drawn inverted; an empty slot is dim. The word was tried in the square first and did not fit, 56.4 points of text in a 40 point square, so a glyph is drawn to the square it is given instead.

Since the human's decision of 2026-11-19, which reverses "a slot carries its number alone" and "a left click recalls a slot that holds values and captures into one that is empty": the gestures are those of Max's `preset` object, and a filled slot says what it holds.

- **A click recalls.** On a slot holding nothing it recalls nothing and the status bar says what to press instead. One gesture no longer means two things depending on a state the slot showed only as a change of border.
- **A shift click captures** into any slot, empty or full, replacing what it holds.
- **A shift and option click empties a slot** (option is alt away from macOS). Until this decision a slot could never be emptied, only replaced.
- None of the three asks for a confirmation, and none can be undone. The Inspector is a momentary tool for inspecting and debugging, not a control surface to be performed with.
- While a modifier is held, the slot under the pointer draws what the click would do in place of its number: the capture glyph, or the close glyph on a slot that would be emptied.
- The right click menu names **Recall**, **Capture** and **Clear** in words, for a pointer that holds no modifier.

A filled slot carries, under its number, how many values it holds and the name of the server it was captured on, cut to the square so that nothing a slot draws leaves it whatever a server calls itself. The square is 48 points, grown from 40 to take the two lines. One line under the grid names the three gestures and the scope a capture would take, "every writable node" or "the pinned nodes", so that none of them has to be found by trying.

The slot last recalled is kept in the view for the session and never in the config, which 9.7 fixes the contents of, and it is set only once a recall has run, so the mark follows what was sent (law 1). Emptying that slot clears the mark with it: an empty slot drawn inverted would say it holds what was just thrown away.

- Capture takes every writable method of the loaded tree of the selected server or, when nodes of that server are pinned, only the pinned ones. No selection interface: the pinned set states the scope. A method's value is the value sent and not yet confirmed if there is one, else the value read; a method with neither, or with an impulse, nil or array argument, is skipped, and the count says so, naming both reasons since it cannot tell them apart.
- A slot records the server it came from (`host:port` and name), each method's path, type tags and arguments.
- Recall sends every captured value to the selected server at once, as separate messages to the OSC destination (7.5), shown in the traffic log as one block (9.5). Against another server, or a server whose tree changed, it sends what matches, a writable method at the same path with the same type tags, and reports the rest as a short count. It never blocks.
- Slots are kept in the config (9.7).

### 9.10 Map tab

A fourth tab, beside Tree, JSON and Traffic, drawing the setup as it is published rather than as the user remembers it. It is the answer to one question: is this parameter connected, and to what.

**The map.** One node per discovered or manually entered server, whatever its state, carrying the name its `HOST_INFO` declares, however it came into the list, its address on the line below (7.2, CLAUDE.md law 2); the name it was found or entered under when it declares none. One node per peer that is not itself a known server: a client identified only by `IP` and `PORT`, or an unmatched `SENDERS` entry. One edge per `CLIENTS` entry, drawn from the peer to the server it is connected to, carrying its `PACKETS` count. `SENDERS` edges are drawn in a second, visibly distinct way, because a UDP source that holds no WebSocket is a weaker fact than a named client.

Every node says what is known about it and nothing more:

- A server that does not declare `EXTENSIONS.PEERS` is drawn, and labelled as not publishing its peers. It has no edges. No edge is ever inferred from traffic, from mDNS or from a port number.
- A server that declares it but whose `?PEERS` fails is labelled with the failure and its reason.
- A client with no `NAME` is labelled by `IP` and `PORT`, as an unnamed client. It is never given the name of a server that happens to share its address.
- The node that is this application identifies itself as such, since the application appears in the `?PEERS` of every server it is connected to.
- The map states the age of its last reading, per server. A reading older than three poll intervals is marked stale rather than redrawn as current.

Layout is computed by forces: nodes repel, the two ends of an edge attract, so that who is connected to whom shows as clusters, spread over the canvas; a fixed seed and a fixed number of iterations, computed when the map opens and when its structure changes, then still. Since the human's decision of 2026-11-14, which reverses "no node dragging, no saved positions": a node can be dragged, and the position set by hand wins over the computation and is kept (9.7); Release, beside Fit, lets go of every position set by hand. A click lights a node, its edges and its neighbours, the rest dimmed, with no animation; a second click or Escape puts it out. A click on a server's node selects that server for the whole window, as the list does; a double click also opens its tree at its root. A click on a node that is not a known server only lights it. No canvas to design: no node is created, joined or removed by hand. A setup of four or five devices is the case to serve; a hundred nodes is not. A text that would be drawn under 9 points on screen is not drawn at all: text drawn at a size nobody reads implies it can be read. Every server's name is always drawn and readable: the map never zooms out past the scale at which a name is 9 points. When the map does not hold in the canvas with every node's lines readable, it is drawn compact: a server as its name alone, a peer as a dot with its name beside it, what else they say on hover. When room is short, what goes first is an edge's label, then a client's name, never a server's name. Fit shows the whole map when it holds at the readable scale, else as much of it as does, the rest reached by panning. The layout follows the shape of the canvas.

**The tree.** In the metadata column of 9.2, a method whose full path appears in the `LISTEN` list of at least one peer other than this application carries a listener badge with the count of those peers, and their names on hover. This application's own connection is left out: it listens to every method on screen or pinned (7.4), so counting it would badge every visible row and answer nothing. It is found by the local address of its own WebSocket, address and port, never by its name: a client that gives the same name from another socket is another peer and counts. When the server sees it at another address, behind a translation, it is not found, and its connection counts as any peer's. Matching is exact, because `LISTEN` is not recursive (7.4): a container never carries the badge, and a listener on `/foo` never marks `/foo/bar`. A server that does not publish its peers shows no badge at all, which is not the same as a badge showing zero, and the column says which of the two it is.

**What this is not.** The map reads. It does not connect, disconnect or reroute anything, and keeps nothing but the positions of its nodes set by hand (section 3, 9.7).

### 9.11 The File menu

The one place where anything is written to a file or read from one, by the human's decision of 2026-11-23: no pane or tab draws an export button of its own. It sits beside Theme and About at the bottom of the server pane; on macOS it is the File menu of the menu bar instead, second after the application menu. Every item opens the system's own dialog, asked for on the UI thread and answered on the runtime, so the window never waits on it (6.2); one dialog at a time. A dialog opens where the last file was chosen in the session, else in the exports folder beside the config.

- **Save Project…** (Cmd or Ctrl S) writes a project file, `.oscqi`: the manual entries, the OSC ports set by the user, the pinned paths, the sixteen preset slots and the positions of the map's nodes. What belongs to this machine stays in the config: the window, the theme, the writable filter, the folded preset section, the peers poll interval. A project is a snapshot: there is no current project and no unsaved state, the config keeps saving itself as before (9.7).
- **Open Project…** (Cmd or Ctrl O) replaces the project whole: the manual servers go, with their connections, and the project's come in; the discovered servers stay and take the settings the project has for them. Before anything is replaced, the project in use is written to `exports/autosave-<time>.oscqi`; if it cannot be, nothing is opened. No confirmation box.
- **Export ▸ Server List…** writes every server, discovered and manual, with its name, origin, address, port and state. **Document…** writes the document of the selected server exactly as it arrived (9.4). **Traffic…** writes the whole log of the selected server, whatever the tab filters. **Presets…** writes the sixteen slots. An item with nothing to write is disabled, and says why if reached from the macOS menu bar. The map is not exported.
- **Import ▸ Server List…** adds every server of a list as a manual entry, those already listed excepted, as many as the list holds; a device that speaks OSC alone is skipped. **Presets…** replaces the sixteen slots, the empty ones included, as the `read` of Max's `preset` object does.

Every file read comes from outside (section 11): at most 32 MB, its format and version checked, every manual entry and every slot checked, and nothing of a file that fails one check is applied.

## 10. Performance budgets

These are requirements, and M4 verifies them with a committed benchmark against the synthetic server.

| Scenario | Budget |
| --- | --- |
| Cold start to window visible | under 300 ms |
| Parse and model a 5000 node document | under 150 ms |
| Frame time while scrolling that tree | under 8 ms at p95 |
| Idle CPU, connected, 50 active listens | under 1 percent of one core |
| Idle repaints, no input reaching the window | zero |
| Slider drag to UDP packet leaving the socket | under 2 ms |
| Resident memory with 5000 nodes connected | under 150 MB |
| Release binary size, macOS aarch64 | under 25 MB |
| Frame time on the map tab, 8 servers and 24 peers | under 8 ms at p95 |
| Idle repaints with the map tab visible, 8 servers | one per poll interval and no more |
| Idle repaints with the map tab not visible | zero, as above |

If a budget cannot be met, record the measured number and the reason in `docs/decisions.md`. Do not quietly relax the table.

Idle means no input reaching the window. Each input event that does reach it costs at least 3 frames in `egui`: the frame of the event, the repaint `egui` asks for after any input, and the second pass it runs after every immediate request. That floor belongs to `egui`; it is documented, not worked around. Amended on 2026-10-12 by the human's ruling.

Closed on 2026-10-12: every budget is measured and met, with the final numbers and how each was taken in `docs/decisions.md`.

The three map lines were added with 9.10. The zero idle repaint budget is kept by polling `?PEERS` only while the map is the visible tab: the map is the one place in the application where a timer may wake the window, and it is why it may not do so from behind another tab.

The `eframe` renderer stays `wgpu`. If the binary size budget fails at M5, switch to `glow` then, not before.

## 11. Error handling

Every failure has a user facing message naming what failed and what the user can do. No `unwrap` outside tests. No panic path reachable from network input.

Cases that must be handled explicitly, each with a test:

- HTTP refused, timed out, or returned a status other than 200 and 204.
- Attribute query answered with 204, or with 200 and an empty object: not an error, the attribute is shown as unavailable.
- `HOST_INFO` with `OSC_TRANSPORT` `TCP`.
- Response body that is not JSON, or is JSON but not an address space.
- `HOST_INFO` missing, or lacking an OSC port (inferred from the HTTP port).
- WebSocket advertised but refusing connections, or dropping mid session.
- Node whose `TYPE` and `VALUE` disagree in length.
- Per argument attributes as nested arrays, with `null` entries, or as a single scalar.
- Node without `CONTENTS` and without `TYPE`.
- Path containing characters that are legal in JSON but not in OSC.
- Server disappearing from mDNS while connected.
- Two servers advertising the same instance name.
- IPv6 only advertisement.
- A document deep enough to blow a recursive parser. Parse iteratively or cap depth at 64 and report.

## 12. Testing and proof

Three layers, all runnable by `cargo test` except where noted.

1. Unit tests in `oscq-core` over committed JSON fixtures in `tests/fixtures/`. Capture real documents from VDMX, OSCQuery Helper and ossia and commit them. Hand written fixtures alone are not acceptable: real servers deviate from the spec and that is the point of this layer.
2. Integration tests against a synthetic OSCQuery server implemented inside the test suite, covering: HTTP only server, WebSocket server, server that drops the WebSocket mid session, 5000 node document, malformed document, and a server whose OSC port differs from its HTTP port.
3. Manual acceptance against real software, run by the human, scripted as a checklist in `docs/acceptance.md`. The agent cannot run this and must not claim it passed. The checklist covers Vidvox OSCQuery Helper, VDMX if present, and an ossia based patch.

A measurement from the synthetic server is not proof that the app works against real software. Report both separately, and say which is which.

## 13. Build, CI, distribution

- `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` on every push, on all three platforms.
- GitHub Actions matrix: `macos-latest` building both aarch64 and x86_64 then joining them with `lipo` into a universal binary, `windows-latest` for x86_64 MSVC, `ubuntu-22.04` for x86_64 glibc.
- Artifacts on every tagged commit: a macOS `.app` inside a zip; a Windows `.exe`, unsigned; a Linux binary and a `.desktop` file in a tarball.
- No notarisation and no signing in v1, which left a disabled signing step in the macOS workflow. Since the human's decision of 2026-11-22, from 0.6.0: on a tag, a job of its own signs the macOS `.app` with a Developer ID, notarises it and staples the ticket, with secrets kept in a GitHub environment that accepts tags `v*` only, so no branch push can reach them. The Windows `.exe` stays unsigned.
- The documentation describes the first run procedure in plain language: the unsigned one for Windows and for macOS up to 0.5.1, the signed one for macOS from 0.6.0.
- Linux build dependencies are listed in the workflow and in DEVELOPMENT.md. Do not assume a desktop environment is present in CI.

## 14. Milestones

Each milestone ends with a commit on its own branch, a passing CI run, and the stated verifiable condition met. Do not start the next one before the current condition is demonstrably true.

**M0, protocol groundwork.** Fetch the proposal, write `docs/protocol-notes.md`, confirm or correct every VERIFY item in this document, scaffold the workspace, set up CI with fmt, clippy and test on three platforms.
Done when: CI is green on all three platforms on an empty workspace, and `docs/protocol-notes.md` lists each VERIFY item with its confirmed answer and source.

**M1, core client, no UI.** `oscq-core`: types, deserialiser, HTTP client, `HOST_INFO`, partial value queries, OSC sending. Fixtures and the synthetic server.
Done when: `cargo test` passes, and an example binary prints the full tree of a running OSCQuery Helper and successfully sends a value that the Helper's target receives.

**M2, discovery.** `oscq-discovery` with `mdns-sd`, the multi interface and deduplication rules, manual entry.
Done when: an example binary lists OSCQuery Helper on the LAN within two seconds on macOS, and the same binary built in CI does so on Windows and Linux when run by the human.

**M3, the application.** The window, the three tabs, the virtualised tree, the widget table, persistence.
Done when: the human can browse an address space and change a value from the app on macOS, and the JSON and traffic tabs show correct content.

**M4, WebSocket and performance.** Listen and ignore discipline, reconnection, binary OSC frames, the benchmark against the 5000 node synthetic server, every budget in section 10 measured and recorded.
Done when: a value changed inside VDMX or Helper updates in the app without user action, and the measured numbers are committed in `docs/decisions.md`.

**M5, release.** README, acceptance checklist, tagged build, three unsigned artifacts.
Done when: the artifacts from a tagged CI run launch and connect on all three platforms.

**M6, interface rework and working surface.** The visual system of 9.1, the three column tree of 9.2, the one line status bar, the server list with removable manual entries and the OSC port field in the server pane, pinned nodes (9.8), presets (9.9), the traffic direction filter and the right click copy of a path. Every budget of section 10 still holds, measured again with the real binary tests.
Done when: every section 10 budget is met with the real binary tests passing; headless tests lock the removal of a manual entry, the pinned panel, a capture and recall cycle including a recall against another server, and the traffic direction filter; CI is green; the human has looked at the window on the Mac.

**M7, peers and the map.** The `PEERS` and `CLIENT_NAME` extension in `oscq-core` (7.6), the map tab (9.10), the listener badge in the tree, and the three map budgets of section 10. The synthetic server gains `EXTENSIONS`, `?PEERS` and `CLIENT_NAME` so that the whole path is testable in CI, including a server that declares the extension and then fails on `?PEERS`, and a server that declares nothing.
Done when, in CI: headless tests lock the absent declaration drawing no edge and no badge, the exact and non recursive match of the listener badge, the loop edge of a server connected to itself, the ambiguous edge of two servers sharing one name, the stale marking past three intervals, and zero idle repaints with the map tab not visible; the three map budgets are measured with the real binary tests. Done when, on the human's machine, which CI cannot prove: two servers that declare the extension are both drawn with the edge between them, and the badge appears on exactly the methods their peers listen to and leaves when a peer stops listening.

## 15. Conventions

- Branches: `void/<topic>`. Never commit to `main` directly. Never merge, the human merges.
- Repository documentation and all public facing text in English.
- The development conventions are internal and not published. `CLAUDE.md` holds the laws this repository is held to, drawn from this document; where the two disagree, this document wins.

## 16. Reporting

At the end of every working session, report: what was done, which files were touched, the branch and commit hash, what could not be proved and why, and any conflict between these instructions and the execution environment.

Specifically, you cannot prove anything that depends on the human's machine, their LAN, or a third party host application. Measurements against the synthetic server are not evidence that the app works against VDMX. Say so rather than implying coverage you do not have.

## 17. Open questions, for the human

Answer before M3 if possible, neither blocks M0 to M2.

1. Should a connected server's address space be exportable to a JSON file for offline inspection, or is the JSON tab's save button enough. Answered on 2026-11-23: from the File menu, with the server list, the traffic and the presets (9.11).
2. Pinned nodes, a small panel of paths kept visible across subtree navigation, is currently planned as a config field only. Should it get a dedicated pane in v1 or wait. Answered on 2026-10-13: a dedicated panel, in M6 (9.8).
