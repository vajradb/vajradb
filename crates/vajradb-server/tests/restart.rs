//! Starts the server binary, writes points over HTTP, kills and restarts it, stops it (which
//! seals) and restarts it again, and checks the queries give the points back.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use serde_json::{Value, json};

struct Server {
    child: Child,
    addr: String,
}

impl Server {
    fn start(dir: &Path) -> Server {
        Server::start_with(dir, &[])
    }

    fn start_with(dir: &Path, args: &[&str]) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_vajradb-server"))
            .args(["--dir", dir.to_str().unwrap(), "--listen", "127.0.0.1:0"])
            .args(args)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let addr = line
            .trim()
            .strip_prefix("listening on ")
            .unwrap()
            .to_string();
        Server { child, addr }
    }

    /// Sends a request and returns the status and the body.
    fn send(&self, method: &str, path: &str, body: &str) -> (u16, String) {
        let (head, body) = self.exchange(method, path, body);
        (head[9..12].parse().unwrap(), body)
    }

    /// Sends a request and returns the answer's head (status line and headers) and body.
    fn exchange(&self, method: &str, path: &str, body: &str) -> (String, String) {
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
        (head.to_string(), body.to_string())
    }

    fn ok(&self, method: &str, path: &str, body: &str) -> String {
        let (status, answer) = self.send(method, path, body);
        assert!(status < 300, "{method} {path}: {status} {answer}");
        answer
    }

    /// Every query's answer for `tag`, as text.
    fn queries(&self, tag: &str) -> Vec<String> {
        let tag = tag.replace('/', "%2F");
        [
            format!("/recorded?tag={tag}&start=0&end=2000"),
            format!("/interpolated?tag={tag}&start=-5&end=2005&interval=7"),
            format!("/plot?tag={tag}&start=0&end=1999&intervals=50"),
            format!("/time-weighted?tag={tag}&start=100&end=1900"),
            format!("/snapshot?tag={tag}"),
        ]
        .iter()
        .map(|q| self.ok("GET", q, ""))
        .collect()
    }

    /// Stops it as systemd would, with SIGTERM, and waits for a clean exit.
    fn stop(mut self) {
        let pid = self.child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .unwrap()
                .success()
        );
        assert!(self.child.wait().unwrap().success());
    }
}

/// Kills the server, so a failed test leaves none behind.
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const DOOR: &str = "plant/area1/TI-101";
const EXACT: &str = "plant/area1/FQ-200";
const DEV: f64 = 0.5;
/// The swinging door tag's maximum time between stored points.
const MAX_GAP: i64 = 50;

fn reading(t: i64) -> f64 {
    10.0 * (t as f64 / 100.0).sin() + 0.3 * ((t * 7919) % 13) as f64 / 13.0
}

#[test]
fn points_survive_a_kill_and_a_seal() {
    let dir = std::env::temp_dir().join(format!("vajradb-server-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let server = Server::start(&dir);
    for (tag, codec) in [(DOOR, "swinging_door"), (EXACT, "lossless")] {
        let settings =
            json!({"tag": tag, "codec": codec, "dev": DEV, "step": 0.1, "max_gap": MAX_GAP});
        server.ok("PUT", "/tags", &settings.to_string());
    }
    for batch in 0..20 {
        let points: Vec<Value> = (batch * 100..batch * 100 + 100)
            .flat_map(|t| {
                // The exact tag goes Bad for a while, and has some Uncertain readings.
                let q = match t {
                    1200..1300 => 0x8000_0000u32,
                    _ if t % 17 == 0 => 0x4000_0000,
                    _ => 0,
                };
                [
                    json!({"tag": DOOR, "t": t, "v": reading(t)}),
                    json!({"tag": EXACT, "t": t, "v": t as f64 * 0.01, "q": q}),
                ]
            })
            .collect();
        server.ok("POST", "/points", &Value::from(points).to_string());
    }
    // Rejected: a tag not in the catalog.
    let unknown = json!([{"tag": "nope", "t": 5, "v": 1.0}]).to_string();
    assert_eq!(server.send("POST", "/points", &unknown).0, 400);
    assert_eq!(server.send("GET", "/snapshot?tag=nope", "").0, 404);

    let before = [server.queries(DOOR), server.queries(EXACT)];
    drop(server); // SIGKILL

    // Replayed from the write-ahead log: every answer is the same.
    let server = Server::start(&dir);
    assert_eq!([server.queries(DOOR), server.queries(EXACT)], before);
    server.stop(); // seals

    let archive = std::fs::read_dir(dir.join("archive")).unwrap().count();
    assert_eq!(archive, 2, "one data file and its summary");
    let server = Server::start(&dir);
    // The current value survives the seal, as stored (within the bound).
    let current: Value = serde_json::from_str(&server.queries(DOOR)[4]).unwrap();
    assert_eq!(current["t"], 1999);
    assert!((current["v"].as_f64().unwrap() - reading(1999)).abs() <= DEV + 1e-9);
    // The lossless tag reads back the same, now from the archive.
    assert_eq!(server.queries(EXACT), before[1]);
    let recorded: Vec<Value> = serde_json::from_str(&server.queries(EXACT)[0]).unwrap();
    assert_eq!(recorded.len(), 2000);
    for (t, p) in recorded.iter().enumerate() {
        assert_eq!(p["v"].as_f64().unwrap(), t as f64 * 0.01);
    }
    // A late point, older than sealed ones, is taken and merged in, and survives a seal.
    let late = json!([{"tag": DOOR, "t": 500, "v": 42.0}]).to_string();
    server.ok("POST", "/points", &late);
    server.stop();
    let server = Server::start(&dir);
    // The swinging door tag is within its error bound at every reading, the late one exact.
    let path = format!(
        "/interpolated?tag={}&start=0&end=1999&interval=1",
        DOOR.replace('/', "%2F")
    );
    let values: Vec<Value> = serde_json::from_str(&server.ok("GET", &path, "")).unwrap();
    assert_eq!(values.len(), 2000);
    for (t, p) in values.iter().enumerate() {
        let v = p["v"].as_f64().unwrap();
        if t == 500 {
            assert_eq!(v, 42.0);
        } else {
            assert!((v - reading(t as i64)).abs() <= DEV + 1e-9, "t {t}: {v}");
        }
    }
    // The stored points are never further apart than the tag's maximum gap.
    let path = format!(
        "/recorded?tag={}&start=0&end=1999",
        DOOR.replace('/', "%2F")
    );
    let recorded: Vec<Value> = serde_json::from_str(&server.ok("GET", &path, "")).unwrap();
    let times: Vec<i64> = recorded.iter().map(|p| p["t"].as_i64().unwrap()).collect();
    assert!(times.len() >= 2000 / MAX_GAP as usize, "{times:?}");
    assert!(
        times.windows(2).all(|w| w[1] - w[0] <= MAX_GAP),
        "{times:?}"
    );
    // The settings survive restarts through the catalog.
    let tags: Vec<Value> = serde_json::from_str(&server.ok("GET", "/tags", "")).unwrap();
    assert_eq!(tags.len(), 2);
    let door = tags.iter().find(|t| t["tag"] == DOOR).unwrap();
    assert_eq!(door["max_gap"], MAX_GAP);
    server.stop();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_directory_keeps_its_time_unit_and_the_server_reports_it() {
    let dir = std::env::temp_dir().join(format!("vajradb-unit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let unit = |server: &Server| {
        let (head, _) = server.exchange("GET", "/tags", "");
        let line = head.lines().find(|l| l.starts_with("vajradb-time-unit:"));
        line.unwrap().split(':').nth(1).unwrap().trim().to_string()
    };
    let server = Server::start_with(&dir, &["--unit", "s"]);
    assert_eq!(unit(&server), "s");
    server.stop();
    // Restarted without --unit, or with the same, it is still in seconds.
    let server = Server::start(&dir);
    assert_eq!(unit(&server), "s");
    server.stop();
    // Asked for another unit, it refuses to start, naming both.
    let out = Command::new(env!("CARGO_BIN_EXE_vajradb-server"))
        .args(["--dir", dir.to_str().unwrap(), "--listen", "127.0.0.1:0"])
        .args(["--unit", "ms"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.contains("in s, not ms"),
        "{err}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_deleted_tag_is_gone_and_defined_again_starts_empty() {
    let dir = std::env::temp_dir().join(format!("vajradb-delete-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let server = Server::start(&dir);
    // The other tag lossless: the deletion seals, which changes no answer of a lossless tag.
    for (tag, codec) in [(DOOR, "swinging_door"), (EXACT, "lossless")] {
        let settings = json!({"tag": tag, "codec": codec, "dev": DEV, "step": 0.1});
        server.ok("PUT", "/tags", &settings.to_string());
    }
    let write = |server: &Server, tag: &str, times: std::ops::Range<i64>| {
        let points: Vec<Value> = times
            .map(|t| json!({"tag": tag, "t": t, "v": reading(t)}))
            .collect();
        server.ok("POST", "/points", &Value::from(points).to_string());
    };
    // Sealed history, unsealed points and a late one: all of it goes.
    for tag in [DOOR, EXACT] {
        write(&server, tag, 0..1000);
    }
    server.stop();
    let server = Server::start(&dir);
    for tag in [DOOR, EXACT] {
        write(&server, tag, 1000..2000);
    }
    write(&server, DOOR, 500..501);
    let exact = server.queries(EXACT);
    let door = DOOR.replace('/', "%2F");
    assert_eq!(
        server.send("DELETE", &format!("/tags?tag={door}"), "").0,
        204
    );
    let gone = |server: &Server| {
        assert_eq!(
            server.send("DELETE", &format!("/tags?tag={door}"), "").0,
            404
        );
        for q in [
            format!("/recorded?tag={door}&start=0&end=2000"),
            format!("/plot?tag={door}&start=0&end=2000&intervals=5"),
            format!("/snapshot?tag={door}"),
        ] {
            assert_eq!(server.send("GET", &q, "").0, 404, "{q}");
        }
        let tags: Vec<Value> = serde_json::from_str(&server.ok("GET", "/tags", "")).unwrap();
        assert_eq!(tags.len(), 1);
        let p = json!([{"tag": DOOR, "t": 3000, "v": 1.0}]).to_string();
        assert_eq!(server.send("POST", "/points", &p).0, 400);
        // The other tag answers as before.
        assert_eq!(server.queries(EXACT), exact);
    };
    gone(&server);
    drop(server); // SIGKILL right after the deletion
    let server = Server::start(&dir);
    gone(&server);

    // Defined again, it starts empty: only points written after count, and an older time
    // than its old history is on time, not late.
    let settings = json!({"tag": DOOR, "codec": "swinging_door", "dev": DEV, "step": 0.1});
    server.ok("PUT", "/tags", &settings.to_string());
    let recorded = format!("/recorded?tag={door}&start=0&end=3000");
    assert_eq!(server.ok("GET", &recorded, ""), "[]");
    assert_eq!(
        server.send("GET", &format!("/snapshot?tag={door}"), "").0,
        404
    );
    let p = json!([{"tag": DOOR, "t": 700, "v": 1.5}]).to_string();
    server.ok("POST", "/points", &p);
    let only = r#"[{"t":700,"v":1.5,"q":0}]"#;
    assert_eq!(server.ok("GET", &recorded, ""), only);
    server.stop();
    let server = Server::start(&dir);
    assert_eq!(server.ok("GET", &recorded, ""), only);
    assert_eq!(server.queries(EXACT), exact);
    server.stop();
    std::fs::remove_dir_all(&dir).unwrap();
}
