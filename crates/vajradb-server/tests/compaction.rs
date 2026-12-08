//! Drives the server binary through enough seals with late readings that it compacts: the
//! late files are folded in and removed, and every HTTP answer stays the same, also when the
//! server is SIGKILLed during the compaction and restarted.
//!
//! Fifteen late files are written first, each in a seal of its own (`--seal-every 1`), and
//! the directory kept as a fixture. Each run then copies it, sends one of those late batches
//! again (the same readings, so the answers cannot change) and lets the next seal write the
//! sixteenth late file, after which the server compacts.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let addr = line.trim().strip_prefix("listening on ").unwrap().into();
        Server { child, addr }
    }

    fn ok(&self, method: &str, path: &str, body: &str) -> String {
        let mut s = TcpStream::connect(&self.addr).unwrap();
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.addr,
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        s.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head[9..12].starts_with('2'), "{method} {path}: {answer}");
        body.to_string()
    }

    /// Every query's answer for every tag: recorded, interpolated, plot and the snapshot as
    /// text, so they compare bit for bit, and each time-weighted answer as numbers.
    fn answers(&self) -> (String, Vec<(f64, i64)>) {
        let (mut text, mut weighted) = (String::new(), Vec::new());
        for tag in TAGS {
            text += &self.ok("GET", &format!("/snapshot?tag={tag}"), "");
            for (start, end) in [(0, N - 1), (-50, N + 50), (777, 4321), (5003, 5100)] {
                let range = format!("tag={tag}&start={start}&end={end}");
                for query in [
                    "recorded?",
                    "interpolated?interval=7&",
                    "plot?intervals=3&",
                    "plot?intervals=50&",
                ] {
                    text += &self.ok("GET", &format!("/{query}{range}"), "");
                }
                let w: Value =
                    serde_json::from_str(&self.ok("GET", &format!("/time-weighted?{range}"), ""))
                        .unwrap();
                weighted.push((
                    w["integral"].as_f64().unwrap(),
                    w["duration"].as_i64().unwrap(),
                ));
            }
        }
        (text, weighted)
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

const TAGS: [&str; 2] = ["door", "exact"];
/// Readings per tag, one per time unit.
const N: i64 = 6000;
/// Late batches in the fixture, one late file each; one more makes the server compact.
const LATE: i64 = 15;

fn reading(t: i64) -> f64 {
    10.0 * (t as f64 / 100.0).sin() + 0.3 * ((t * 7919) % 13) as f64 / 13.0
}

/// Every seventh reading arrives late, in batch `t * LATE / N`.
fn is_late(t: i64) -> bool {
    t % 7 == 3
}

fn post(server: &Server, times: impl Iterator<Item = i64>) {
    let points: Vec<Value> = times
        .flat_map(|t| TAGS.map(|tag| json!({"tag": tag, "t": t, "v": reading(t)})))
        .collect();
    server.ok("POST", "/points", &Value::from(points).to_string());
}

fn late_batch(k: i64) -> impl Iterator<Item = i64> {
    (k * N / LATE..(k + 1) * N / LATE).filter(|&t| is_late(t))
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

fn same(a: &(String, Vec<(f64, i64)>), b: &(String, Vec<(f64, i64)>), what: &str) {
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

/// The fixture: on-time readings in three seals, then `LATE` late files; and its answers.
fn fixture(base: &Path) -> (PathBuf, (String, Vec<(f64, i64)>)) {
    let dir = base.join("fixture");
    let server = Server::start(&dir);
    for (tag, codec) in TAGS.into_iter().zip(["swinging_door", "lossless"]) {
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
        post(&server, late_batch(k));
        wait("a late seal", || {
            files(&dir, ".late.summary.") == k as usize + 1
        });
    }
    server.stop();
    // Answers after a restart, when each tag's current value is its last sealed point.
    let server = Server::start(&dir);
    let answers = server.answers();
    server.stop();
    assert_eq!(files(&dir, ".late.summary."), LATE as usize);
    (dir, answers)
}

#[test]
fn the_server_compacts_and_answers_as_before_also_after_a_kill() {
    let base = std::env::temp_dir().join(format!("vajradb-compaction-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (fixture, before) = fixture(&base);

    // The sixteenth late file makes the server compact right after its seal.
    let dir = base.join("run");
    copy_dir(&fixture, &dir);
    let server = Server::start(&dir);
    same(&server.answers(), &before, "reopened");
    post(&server, late_batch(0));
    wait("compaction", || {
        files(&dir, ".late.") == 0 && !dir.join("archive/compaction").exists()
    });
    same(&server.answers(), &before, "compacted");
    server.stop();
    let server = Server::start(&dir);
    same(&server.answers(), &before, "compacted, restarted");
    server.stop();

    // Killed at the start of the compaction and at points through it, restarted: the same
    // answers, and the next seal compacts what is left.
    let mut mid = 0;
    let delays = [0, 0, 1, 2, 4, 8, 16, 32, 64, 128];
    for (run, delay) in delays.into_iter().enumerate() {
        let dir = base.join(format!("kill-{run}"));
        copy_dir(&fixture, &dir);
        let server = Server::start(&dir);
        post(&server, late_batch(0));
        let journal = dir.join("archive/compaction");
        // Polled every millisecond; a compaction may still finish unseen.
        wait("compaction to start", || {
            journal.exists() || files(&dir, ".late.") == 0
        });
        std::thread::sleep(Duration::from_millis(delay));
        server.kill();
        mid += journal.exists() as usize;
        let server = Server::start(&dir);
        same(
            &server.answers(),
            &before,
            &format!("killed after {delay} ms"),
        );
        wait("compaction after the restart", || {
            files(&dir, ".late.") == 0 && !journal.exists()
        });
        same(
            &server.answers(),
            &before,
            &format!("killed after {delay} ms, compacted"),
        );
        server.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }
    assert!(mid > 0, "no kill landed mid-compaction");
    eprintln!(
        "{mid} of {} kills left a compaction to finish or undo",
        delays.len()
    );
    std::fs::remove_dir_all(&base).unwrap();
}
