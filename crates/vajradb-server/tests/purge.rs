//! Drives the server binary through `POST /purge`: a deleted tag's history leaves the disk
//! while another tag is written and the others are queried, every answer staying the same,
//! also when the server is SIGKILLed part way through the purge and restarted.
//!
//! The fixture holds three tags written in three seals and four late seals, so the purge has
//! late files to fold in as well as data files to rewrite, and one of the tags deleted.
#![cfg(unix)]

#[path = "../../../tests/first_lines.rs"]
mod first_lines;
use first_lines::first_lines;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Server {
    child: Child,
    addr: String,
}

impl Server {
    /// Starts the server on `dir`, sealing every second.
    fn start(dir: &Path) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_vajradb-server"))
            .args(["--dir", dir.to_str().unwrap(), "--listen", "127.0.0.1:0"])
            .args(["--seal-every", "1"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let line = first_lines(&mut child, 1).remove(0);
        let addr = line.trim().strip_prefix("listening on ").unwrap().into();
        Server { child, addr }
    }

    fn ok(&self, method: &str, path: &str, body: &str) -> String {
        ok(&self.addr, method, path, body)
    }

    /// Every query's answer for the tags kept (see `answers`).
    fn answers(&self) -> Answers {
        answers(&self.addr)
    }

    /// Stops it with SIGTERM, which seals, and waits for a clean exit.
    fn stop(mut self) {
        let pid = self.child.id().to_string();
        let status = Command::new("kill").args(["-TERM", &pid]).status();
        assert!(status.unwrap().success());
        assert!(self.child.wait().unwrap().success());
    }

    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Sends a request to `addr` and returns the connection, without waiting for the answer.
fn send(addr: &str, method: &str, path: &str, body: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    s
}

/// The answer's body; panics unless it is a 2xx.
fn ok(addr: &str, method: &str, path: &str, body: &str) -> String {
    let mut answer = String::new();
    send(addr, method, path, body)
        .read_to_string(&mut answer)
        .unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    assert!(head[9..12].starts_with('2'), "{method} {path}: {answer}");
    body.to_string()
}

/// Recorded, interpolated, plot and the snapshot as text, so they compare bit for bit, and
/// each time-weighted answer as numbers.
type Answers = (String, Vec<(f64, i64)>);

fn answers(addr: &str) -> Answers {
    let (mut text, mut weighted) = (String::new(), Vec::new());
    for tag in KEPT {
        text += &ok(addr, "GET", &format!("/snapshot?tag={tag}"), "");
        for (start, end) in [(0, N - 1), (-50, N + 50), (777, 4321)] {
            let range = format!("tag={tag}&start={start}&end={end}");
            for query in [
                "recorded?",
                "interpolated?interval=7&",
                "plot?intervals=50&",
            ] {
                text += &ok(addr, "GET", &format!("/{query}{range}"), "");
            }
            let w = ok(addr, "GET", &format!("/time-weighted?{range}"), "");
            let w: Value = serde_json::from_str(&w).unwrap();
            weighted.push((
                w["integral"].as_f64().unwrap(),
                w["duration"].as_i64().unwrap(),
            ));
        }
    }
    (text, weighted)
}

/// The tags kept, and the one deleted then purged.
const KEPT: [&str; 2] = ["door", "exact"];
const GONE: &str = "gone";
/// Readings per tag, one per time unit.
const N: i64 = 6000;
/// Late batches in the fixture, one late file each.
const LATE: i64 = 4;

fn reading(t: i64) -> f64 {
    10.0 * (t as f64 / 100.0).sin() + 0.3 * ((t * 7919) % 13) as f64 / 13.0
}

/// Every seventh reading arrives late, in batch `t * LATE / N`.
fn is_late(t: i64) -> bool {
    t % 7 == 3
}

fn post(server: &Server, times: impl Iterator<Item = i64>) {
    let points: Vec<Value> = times
        .flat_map(|t| {
            [KEPT[0], KEPT[1], GONE].map(|tag| json!({"tag": tag, "t": t, "v": reading(t)}))
        })
        .collect();
    server.ok("POST", "/points", &Value::from(points).to_string());
}

/// The number of files in `dir`'s archive whose name contains `part`.
fn files(dir: &Path, part: &str) -> usize {
    std::fs::read_dir(dir.join("archive")).map_or(0, |d| {
        d.filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(part)
        })
        .count()
    })
}

/// Waits up to 20 s for `done`.
fn wait(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn same(a: &Answers, b: &Answers, what: &str) {
    assert!(a.0 == b.0, "{what}: answers differ");
    assert_eq!(a.1.len(), b.1.len());
    // A time-weighted integral read from summaries once the late points are folded in is the
    // same sum in another order: equal up to its last bits.
    for (x, y) in a.1.iter().zip(&b.1) {
        assert_eq!(x.1, y.1, "{what}");
        assert!(
            (x.0 - y.0).abs() <= 1e-12 * y.0.abs().max(1.0),
            "{what}: {x:?} vs {y:?}"
        );
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()));
        } else if e.file_name() != "lock" {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

/// The fixture: three seals of on-time readings, `LATE` late seals, then `GONE` deleted; and
/// the kept tags' answers.
fn fixture(base: &Path) -> (PathBuf, Answers) {
    let dir = base.join("fixture");
    let server = Server::start(&dir);
    for (tag, codec) in
        [KEPT[0], KEPT[1], GONE]
            .into_iter()
            .zip(["swinging_door", "lossless", "lossless"])
    {
        let settings = json!({"tag": tag, "codec": codec, "dev": 0.5, "step": 0.1});
        server.ok("PUT", "/tags", &settings.to_string());
    }
    for k in 0..3 {
        post(
            &server,
            (k * N / 3..(k + 1) * N / 3).filter(|&t| !is_late(t)),
        );
        wait("an on-time seal", || files(&dir, ".summary.") > k as usize);
    }
    for k in 0..LATE {
        post(
            &server,
            (k * N / LATE..(k + 1) * N / LATE).filter(|&t| is_late(t)),
        );
        wait("a late seal", || {
            files(&dir, ".late.summary.") == k as usize + 1
        });
    }
    server.ok("DELETE", &format!("/tags?tag={GONE}"), "");
    server.stop();
    // Answers after a restart, when each tag's current value is its last sealed point.
    let server = Server::start(&dir);
    let answers = server.answers();
    server.stop();
    assert!(dir.join("archive/deleted").exists());
    (dir, answers)
}

#[test]
fn the_server_purges_while_answering_also_after_a_kill() {
    let base = std::env::temp_dir().join(format!("vajradb-purge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (fixture, before) = fixture(&base);

    // Purged while another tag is written and the kept ones queried: every answer the same,
    // every reading written kept.
    let dir = base.join("run");
    copy_dir(&fixture, &dir);
    let server = Server::start(&dir);
    server.ok("PUT", "/tags", r#"{"tag": "live", "codec": "lossless"}"#);
    let done = Arc::new(AtomicBool::new(false));
    let written = Arc::new(AtomicUsize::new(0));
    let busy = {
        let (addr, done, written, before) = (
            server.addr.clone(),
            done.clone(),
            written.clone(),
            before.clone(),
        );
        std::thread::spawn(move || {
            // When each write and each quick query was answered.
            let mut answered = Vec::new();
            for i in 0.. {
                if done.load(Ordering::SeqCst) {
                    break;
                }
                let t = written.load(Ordering::SeqCst);
                let point = json!([{"tag": "live", "t": t, "v": t as f64}]);
                ok(&addr, "POST", "/points", &point.to_string());
                written.fetch_add(1, Ordering::SeqCst);
                answered.push(Instant::now());
                ok(&addr, "GET", "/snapshot?tag=door", "");
                answered.push(Instant::now());
                if i % 20 == 0 {
                    same(&answers(&addr), &before, "while purging");
                }
            }
            answered
        })
    };
    // Let it get going first.
    wait("writes and queries", || written.load(Ordering::SeqCst) > 2);
    let started = Instant::now();
    let purged: Value = serde_json::from_str(&server.ok("POST", "/purge", "")).unwrap();
    let ended = Instant::now();
    done.store(true, Ordering::SeqCst);
    let answered = busy.join().unwrap();
    let during = (answered.iter())
        .filter(|&&t| started < t && t < ended)
        .count();
    eprintln!(
        "{during} writes and queries answered during the purge's {:?}",
        ended - started
    );
    assert_eq!(purged["tags"], json!([GONE]), "{purged}");
    assert!(purged["files"].as_u64().unwrap() >= 3, "{purged}");
    assert!(purged["bytes"].as_i64().unwrap() > 0, "{purged}");
    assert!(!dir.join("archive/deleted").exists());
    assert_eq!(files(&dir, ".late."), 0, "late files folded in");
    same(&server.answers(), &before, "purged");
    // Nothing left to purge.
    let again: Value = serde_json::from_str(&server.ok("POST", "/purge", "")).unwrap();
    assert_eq!(again, json!({"tags": [], "files": 0, "bytes": 0}));
    server.stop();
    let server = Server::start(&dir);
    same(&server.answers(), &before, "purged, restarted");
    let n = written.load(Ordering::SeqCst) as i64;
    let live: Value =
        serde_json::from_str(&server.ok("GET", &format!("/recorded?tag=live&start=0&end={n}"), ""))
            .unwrap();
    assert_eq!(live.as_array().unwrap().len() as i64, n, "every write kept");
    // The deleted name, defined again, starts empty.
    server.ok("PUT", "/tags", r#"{"tag": "gone", "codec": "lossless"}"#);
    let r = server.ok("GET", &format!("/recorded?tag={GONE}&start=0&end={N}"), "");
    assert_eq!(r, "[]");
    server.stop();

    // Killed at the start of the purge and at points through it, restarted: the same answers,
    // and purging again finishes it.
    let mut mid = 0;
    let delays = [0, 0, 1, 2, 4, 8, 16, 32, 64, 128];
    for (run, delay) in delays.into_iter().enumerate() {
        let dir = base.join(format!("kill-{run}"));
        copy_dir(&fixture, &dir);
        let server = Server::start(&dir);
        let _request = send(&server.addr, "POST", "/purge", "");
        let journal = dir.join("archive/compaction");
        let record = dir.join("archive/deleted");
        // Polled every millisecond; a step may still finish unseen.
        wait("the purge to start", || {
            journal.exists() || !record.exists()
        });
        std::thread::sleep(Duration::from_millis(delay));
        server.kill();
        mid += journal.exists() as usize;
        let server = Server::start(&dir);
        let what = format!("killed after {delay} ms");
        same(&server.answers(), &before, &what);
        assert!(!server.ok("GET", "/tags", "").contains(GONE), "{what}");
        let left = record.exists();
        let purged: Value = serde_json::from_str(&server.ok("POST", "/purge", "")).unwrap();
        // The record goes last: what was left of it is purged now.
        let tags = if left { json!([GONE]) } else { json!([]) };
        assert_eq!(purged["tags"], tags, "{what}");
        assert!(!record.exists() && !journal.exists(), "{what}");
        same(&server.answers(), &before, &format!("{what}, purged"));
        server.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }
    assert!(mid > 0, "no kill landed mid-purge");
    eprintln!(
        "{mid} of {} kills left a purge step to finish or undo",
        delays.len()
    );
    std::fs::remove_dir_all(&base).unwrap();
}
