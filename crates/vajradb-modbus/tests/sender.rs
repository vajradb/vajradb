//! Runs a `vajradb-server` and the connectors' sender (`vajradb_connect::send`, which every
//! connector runs; here because a test needs a binary of its crate to find the server's) against it with a batch holding one reading far
//! ahead of the server's clock among good ones: the server refuses the batch whole, the sender
//! splits it, the good readings are stored and the bad one is dropped, counted and shown in
//! its health tag.
//!
//! The server binary must be built: `cargo test` at the workspace root builds it; alone, run
//! `cargo build -p vajradb-server` first.
#![cfg(unix)]

#[path = "../../../tests/first_lines.rs"]
mod first_lines;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vajradb_connect::{Buffer, Client, Counts, ROOT, Reading, health, send};

/// The points stored for `tag` from `start` to `end`, as (t, v).
fn recorded(base: &str, tag: &str, start: i64, end: i64) -> Vec<(i64, f64)> {
    let addr = base.strip_prefix("http://").unwrap();
    let path = format!(
        "/recorded?tag={}&start={start}&end={end}",
        tag.replace('/', "%2F")
    );
    let mut s = TcpStream::connect(addr).unwrap();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut answer = String::new();
    s.read_to_string(&mut answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    if &head[9..12] != "200" {
        return vec![];
    }
    let points: Vec<serde_json::Value> = serde_json::from_str(body).unwrap();
    (points.iter())
        .map(|p| (p["t"].as_i64().unwrap(), p["v"].as_f64().unwrap()))
        .collect()
}

#[test]
fn a_refused_batch_is_split_and_its_good_readings_stored() {
    let server =
        PathBuf::from(env!("CARGO_BIN_EXE_vajradb-modbus")).with_file_name("vajradb-server");
    assert!(
        server.exists(),
        "build the server first: cargo build -p vajradb-server"
    );
    let dir = std::env::temp_dir().join(format!("vajradb-connect-split-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let data = dir.join("data");
    let mut child = Command::new(&server)
        .args(["--dir", data.to_str().unwrap(), "--listen", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let line = first_lines::first_lines(&mut child, 1).remove(0);
    let base = format!("http://{}", line.strip_prefix("listening on ").unwrap());
    let client = Client::new(&base);
    client.define("a").unwrap();

    // Nine good readings and, fifth among them, one an hour ahead (the margin is 10 minutes).
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let t0 = now - 60_000;
    let mut batch: Vec<Reading> = (0..9)
        .map(|i| Reading {
            tag: "a".into(),
            t: t0 + i * 1000,
            v: i as f64,
            q: 0,
        })
        .collect();
    let ahead = now + 3_600_000;
    batch.insert(
        4,
        Reading {
            tag: "a".into(),
            t: ahead,
            v: 99.0,
            q: 0,
        },
    );
    let buffer = Mutex::new(Buffer::open(&dir.join("buffer"), 1 << 20).unwrap());
    buffer.lock().unwrap().append(&batch).unwrap();

    let counts = Counts::default();
    let stop = AtomicBool::new(false);
    let health_tag = format!("{ROOT}test/readings/refused");
    let refused_shown = std::thread::scope(|s| {
        let sender = s.spawn(|| {
            let client = Client::new(&base);
            send(
                &buffer,
                client,
                100,
                Duration::from_millis(50),
                &counts,
                &stop,
                "-",
            )
        });
        let healthy =
            s.spawn(|| health(&buffer, &counts, "test", Duration::from_millis(100), &stop));
        // The health tag shows the refused reading once a health reading after it is stored.
        let deadline = Instant::now() + Duration::from_secs(30);
        let shown = loop {
            let points = recorded(&base, &health_tag, t0, now + 600_000);
            if points.iter().any(|&(_, v)| v == 1.0) || Instant::now() > deadline {
                break points;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        stop.store(true, Relaxed);
        sender.thread().unpark();
        sender.join().unwrap().unwrap();
        healthy.join().unwrap().unwrap();
        shown
    });
    let stored = recorded(&base, "a", t0, ahead + 1);
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);

    let good: Vec<_> = (0..9).map(|i| (t0 + i * 1000, i as f64)).collect();
    assert_eq!(stored, good, "the good readings stored, the one ahead not");
    assert_eq!(counts.refused.load(Relaxed), 1);
    assert_eq!(counts.rejected.load(Relaxed), 0);
    assert!(
        refused_shown.iter().any(|&(_, v)| v == 1.0),
        "{health_tag}: {refused_shown:?}"
    );
}
