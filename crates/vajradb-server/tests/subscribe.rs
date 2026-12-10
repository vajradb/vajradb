//! `GET /subscribe` through the library, with tokens: readings received as they are written,
//! late ones marked; a reconnect from a cursor receiving what it missed, sealed and not; a
//! slow subscriber dropped while writes keep answering; and the token check.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use vajradb_server::{Config, Server};

const READ: &str = "read-token-0123456789abcdef0123456789abcdef";
const ADMIN: &str = "admin-token-0123456789abcdef0123456789abcde";

fn hex_sha256(s: &str) -> String {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, s.as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Serves `dir` in this process with a read and an admin token, sealing every second, and
/// returns its base URL. It ends with the test process.
fn start(dir: &Path) -> String {
    std::fs::create_dir_all(dir).unwrap();
    let tokens = dir.join("tokens");
    let lines = format!("{} read\n{} admin\n", hex_sha256(READ), hex_sha256(ADMIN));
    std::fs::write(&tokens, lines).unwrap();
    let config = Config {
        dir: dir.join("data"),
        listen: "127.0.0.1:0".into(),
        tokens: Some(tokens),
        seal_every: Duration::from_secs(1),
        ..Config::default()
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime.block_on(Server::open(config)).unwrap();
    let base = format!("http://{}", server.addr());
    std::thread::spawn(move || runtime.block_on(server.serve()).unwrap());
    base
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into()
}

fn write(base: &str, points: &Value) -> u16 {
    let r = agent().post(format!("{base}/points"));
    let r = r.header("Authorization", format!("Bearer {ADMIN}"));
    r.header("Content-Type", "application/json")
        .send(points.to_string())
        .unwrap()
        .status()
        .as_u16()
}

fn define(base: &str, tag: &str) {
    let r = agent().put(format!("{base}/tags"));
    let r = r.header("Authorization", format!("Bearer {ADMIN}"));
    let status = r
        .header("Content-Type", "application/json")
        .send(json!({"tag": tag, "codec": "lossless"}).to_string())
        .unwrap();
    assert_eq!(status.status().as_u16(), 204);
}

/// An open subscription: its events as they come.
struct Events(BufReader<Box<dyn Read + Send>>);

impl Events {
    /// The next event's name and data; `None` once the stream ends.
    fn next(&mut self) -> Option<(String, String)> {
        let (mut event, mut data) = (String::new(), String::new());
        loop {
            let mut line = String::new();
            if self.0.read_line(&mut line).unwrap() == 0 {
                return None;
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() && !data.is_empty() {
                return Some((event, data));
            } else if let Some(e) = line.strip_prefix("event:") {
                event = e.trim().into();
            } else if let Some(d) = line.strip_prefix("data:") {
                data = d.trim().into();
            }
        }
    }

    /// The next `n` events, as `(event, data)` with the data parsed.
    fn take(&mut self, n: usize) -> Vec<(String, Value)> {
        (0..n)
            .map(|_| {
                let (e, d) = self.next().expect("an event");
                (e, serde_json::from_str(&d).unwrap())
            })
            .collect()
    }
}

/// `GET /subscribe?query` with `token`: the status, and the events if it is 200.
fn subscribe(base: &str, query: &str, token: Option<&str>) -> (u16, Option<Events>) {
    let mut r = agent().get(format!("{base}/subscribe?{query}"));
    if let Some(t) = token {
        r = r.header("Authorization", format!("Bearer {t}"));
    }
    let answer = r.call().unwrap();
    let status = answer.status().as_u16();
    let reader: Box<dyn Read + Send> = Box::new(answer.into_body().into_reader());
    (
        status,
        (status == 200).then(|| Events(BufReader::new(reader))),
    )
}

fn reading(event: &str, tag: &str, t: i64, v: f64) -> (String, Value) {
    (event.into(), json!({"tag": tag, "t": t, "v": v, "q": 0}))
}

#[test]
fn subscribe_receive_and_catch_up() {
    let tmp = std::env::temp_dir().join(format!("vajradb-subscribe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let base = start(&tmp);
    for tag in ["plant/a", "plant/b", "other"] {
        define(&base, tag);
    }

    // Tokens: none refused, a read token enough; bad requests refused before streaming.
    assert_eq!(subscribe(&base, "tag=plant/a", None).0, 401);
    assert_eq!(subscribe(&base, "", Some(READ)).0, 400);
    assert_eq!(subscribe(&base, "tag=nope", Some(READ)).0, 404);
    assert_eq!(subscribe(&base, "tag=other&after=x", Some(READ)).0, 400);

    // A path and a tag: their readings as written, late ones marked, others' left out.
    let (_, events) = subscribe(&base, "path=plant/&tag=other", Some(READ));
    let mut events = events.unwrap();
    let batch = json!([
        {"tag": "plant/a", "t": 10, "v": 1.0},
        {"tag": "plant/b", "t": 10, "v": 2.0},
        {"tag": "plant/a", "t": 20, "v": 3.0},
        {"tag": "plant/a", "t": 15, "v": 4.0},
    ]);
    assert_eq!(write(&base, &batch), 204);
    let mut late = reading("reading", "plant/a", 15, 4.0);
    late.1["late"] = json!(true);
    assert_eq!(
        events.take(4),
        [
            reading("reading", "plant/a", 10, 1.0),
            reading("reading", "plant/b", 10, 2.0),
            reading("reading", "plant/a", 20, 3.0),
            late,
        ]
    );
    assert_eq!(
        write(&base, &json!([{"tag": "other", "t": 5, "v": 9.0}])),
        204
    );
    assert_eq!(events.take(1), [reading("reading", "other", 5, 9.0)]);
    drop(events);

    // Missed while away: some sealed into the archive, some not.
    assert_eq!(
        write(&base, &json!([{"tag": "plant/a", "t": 30, "v": 5.0}])),
        204
    );
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(
        write(&base, &json!([{"tag": "plant/a", "t": 40, "v": 6.0}])),
        204
    );
    let (_, events) = subscribe(&base, "tag=plant/a&after=20", Some(READ));
    let mut events = events.unwrap();
    assert_eq!(
        events.take(2),
        [
            reading("recorded", "plant/a", 30, 5.0),
            reading("recorded", "plant/a", 40, 6.0),
        ]
    );
    // Then live, each once.
    assert_eq!(
        write(&base, &json!([{"tag": "plant/a", "t": 50, "v": 7.0}])),
        204
    );
    assert_eq!(events.take(1), [reading("reading", "plant/a", 50, 7.0)]);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn a_slow_subscriber_is_dropped_and_writes_go_on() {
    let tmp = std::env::temp_dir().join(format!("vajradb-subscribe-slow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let base = start(&tmp);
    define(&base, "a");
    // Never read until the writes are done.
    let (_, slow) = subscribe(&base, "tag=a", Some(READ));
    let mut slow = slow.unwrap();
    for k in 0..400 {
        let batch: Vec<_> = (0..1000)
            .map(|i| json!({"tag": "a", "t": k * 1000 + i, "v": i}))
            .collect();
        let started = Instant::now();
        assert_eq!(write(&base, &Value::from(batch)), 204);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "write {k} held up"
        );
    }
    let mut last = None;
    while let Some(event) = slow.next() {
        last = Some(event);
    }
    let (event, message) = last.expect("events, then the stream's end");
    assert_eq!(event, "dropped", "{message}");
    assert!(message.contains("too slow"), "{message}");
    let _ = std::fs::remove_dir_all(&tmp);
}
