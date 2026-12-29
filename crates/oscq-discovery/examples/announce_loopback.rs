//! Announces one OSCQuery server at `127.0.0.1` and at no other address.
//!
//! ```text
//! cargo run -p oscq-discovery --example announce_loopback -- NAME PORT
//! cargo run -p oscq-discovery --example announce_loopback -- NAME PORT --for 30
//! ```
//!
//! This is the announcement of a server bound to localhost whose mDNS library was given that one
//! address: a record set holding `127.0.0.1` alone, sent over IPv4. The system's own responder
//! does otherwise: on macOS, `dns-sd -R` announces over IPv4 and over IPv6. Nothing listens on
//! PORT, the announcement is all there is, which is enough for a row in a list of discovered
//! servers.
//!
//! Withdrawn with a goodbye when Return is pressed, or after the seconds given to `--for`.
//! Killed instead, it says no goodbye and its row stays live until its records expire.

use std::collections::HashMap;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceInfo};
use oscq_discovery::OSCQUERY_SERVICE;

fn usage() -> ! {
    eprintln!("usage: announce_loopback NAME PORT [--for SECONDS]");
    std::process::exit(2);
}

fn fail(what: &str, why: impl std::fmt::Display) -> ! {
    eprintln!("{what}: {why}");
    std::process::exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (name, port, hold) = match args.as_slice() {
        [name, port] => (name, port.parse::<u16>().ok(), None),
        [name, port, flag, seconds] if flag == "--for" => match seconds.parse::<u64>() {
            Ok(s) => (name, port.parse::<u16>().ok(), Some(Duration::from_secs(s))),
            Err(_) => usage(),
        },
        _ => usage(),
    };
    let Some(port) = port else { usage() };

    let daemon = match ServiceDaemon::new() {
        Ok(daemon) => daemon,
        Err(e) => fail("the mDNS daemon did not start", e),
    };
    let info = match ServiceInfo::new(
        OSCQUERY_SERVICE,
        name,
        &format!("oscq-announce-{port}.local."),
        "127.0.0.1",
        port,
        None::<HashMap<String, String>>,
    ) {
        Ok(info) => info,
        Err(e) => fail("not a name that can be announced", e),
    };
    let fullname = info.get_fullname().to_owned();
    if let Err(e) = daemon.register(info) {
        fail("the announcement was refused", e);
    }
    println!("announcing {fullname} at 127.0.0.1:{port}, and at no other address");

    match hold {
        Some(hold) => {
            println!("withdrawn in {} s", hold.as_secs());
            std::thread::sleep(hold);
        }
        None => {
            println!("press Return to withdraw it");
            let mut line = String::new();
            // No terminal to read: stay announced until killed.
            if matches!(std::io::stdin().read_line(&mut line), Ok(0) | Err(_)) {
                loop {
                    std::thread::park();
                }
            }
        }
    }

    match daemon.unregister(&fullname) {
        Ok(done) => {
            let _ = done.recv_timeout(Duration::from_secs(5));
            println!("withdrawn, with a goodbye");
        }
        Err(e) => eprintln!("the goodbye was not sent: {e}"),
    }
    let _ = daemon.shutdown();
}
