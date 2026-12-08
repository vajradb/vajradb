//! Runs an embedded MQTT broker, a `vajradb-server` and the connector, publishes readings in
//! both styles (plain Unified Namespace JSON and Sparkplug B) and checks the server stored them
//! under the right tags, skipping a tag not in its catalog.
//!
//! The server binary must be built: `cargo test` at the workspace root builds it; alone, run
//! `cargo build -p vajradb-server` first.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use prost::Message;
use rumqttc::{MqttOptions, QoS};
use serde_json::{Value, json};
use vajradb_mqtt::sparkplug::{
    Metric, Payload, PropertyNumber, PropertySet, PropertyValue, Value as Sv, datatype,
};

/// A child process, killed when dropped so a failed test leaves none behind.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts `program` and returns it with the first line it prints.
fn start(program: PathBuf, args: &[&str]) -> (Process, String) {
    let mut child = Command::new(&program)
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("{}: {e}", program.display()));
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    (Process(child), line.trim().to_string())
}

/// Sends an HTTP request and returns the status and the body.
fn http(addr: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answer = String::new();
    s.read_to_string(&mut answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    (head[9..12].parse().unwrap(), body.to_string())
}

/// The points stored for `tag`, as (t, v, q); empty if the tag is unknown.
fn recorded(addr: &str, tag: &str) -> Vec<(i64, f64, u32)> {
    let path = format!(
        "/recorded?tag={}&start=0&end=9999999999999",
        tag.replace('/', "%2F")
    );
    let (status, body) = http(addr, "GET", &path, "");
    if status != 200 {
        return vec![];
    }
    let points: Vec<Value> = serde_json::from_str(&body).unwrap();
    points
        .iter()
        .map(|p| {
            let t = p["t"].as_i64().unwrap();
            (t, p["v"].as_f64().unwrap(), p["q"].as_u64().unwrap() as u32)
        })
        .collect()
}

/// An embedded broker on a free port.
fn broker() -> u16 {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let connections = json!({
        "connection_timeout_ms": 60000,
        "max_payload_size": 1048576,
        "max_inflight_count": 100,
        "dynamic_filters": true
    });
    let config = json!({
        "id": 0,
        "router": {
            "max_connections": 100,
            "max_outgoing_packet_count": 200,
            "max_segment_size": 104857600,
            "max_segment_count": 10
        },
        "v4": {"1": {
            "name": "v4-1",
            "listen": format!("127.0.0.1:{port}"),
            "next_connection_delay_ms": 1,
            "connections": connections
        }},
        "connections": connections
    });
    let config: rumqttd::Config = serde_json::from_value(config).unwrap();
    std::thread::spawn(move || rumqttd::Broker::new(config).start().unwrap());
    port
}

fn metric(name: Option<&str>, alias: u64, timestamp: u64, datatype: u32, value: Sv) -> Metric {
    Metric {
        name: name.map(String::from),
        alias: Some(alias),
        timestamp: Some(timestamp),
        datatype: Some(datatype),
        is_null: None,
        properties: None,
        value: Some(value),
    }
}

fn sparkplug(metrics: Vec<Metric>) -> Vec<u8> {
    Payload {
        timestamp: None,
        metrics,
        seq: Some(0),
    }
    .encode_to_vec()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

const TI: &str = "plant/area1/TI-101";
const PI: &str = "plant/area1/PI-102";
const UPTIME: &str = "factory/edge1/Uptime";
const TEMP: &str = "factory/edge1/plc1/Temperature";
const T0: u64 = 1_700_000_000_000;
const BAD: u32 = 0x8000_0000;

#[test]
fn readings_in_both_styles_are_stored_under_their_tags() {
    let port = broker();
    let dir = std::env::temp_dir().join(format!("vajradb-mqtt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_vajradb-mqtt"));
    let server_bin = bin.with_file_name("vajradb-server");
    assert!(
        server_bin.exists(),
        "build the server first: cargo build -p vajradb-server"
    );
    let dir_arg = dir.to_str().unwrap();
    let (_server, line) = start(server_bin, &["--dir", dir_arg, "--listen", "127.0.0.1:0"]);
    let addr = line.strip_prefix("listening on ").unwrap().to_string();
    for tag in [TI, PI, UPTIME, TEMP] {
        let settings = json!({"tag": tag, "codec": "lossless"}).to_string();
        assert_eq!(http(&addr, "PUT", "/tags", &settings).0, 204);
    }

    let broker_arg = format!("127.0.0.1:{port}");
    let server_arg = format!("http://{addr}");
    let (_connector, line) = start(
        bin,
        &[
            "--broker",
            &broker_arg,
            "--server",
            &server_arg,
            "--topic",
            "plant/#",
            "--topic",
            "spBv1.0/#",
            "--batch-ms",
            "100",
        ],
    );
    assert!(line.starts_with("subscribed"), "{line}");

    let (client, mut connection) =
        rumqttc::Client::new(MqttOptions::new("test-publisher", "127.0.0.1", port), 100);
    std::thread::spawn(move || for _ in connection.iter() {});
    let publish = |topic: &str, payload: Vec<u8>| {
        client
            .publish(topic, QoS::AtLeastOnce, false, payload)
            .unwrap()
    };

    // Plain topics: a bare number at the receive time, an object with its own time and
    // quality, a tag not in the catalog, and a payload that is not a reading.
    let before = now_ms();
    publish(TI, b"21.5".to_vec());
    let pi = json!({"value": 3.25, "timestamp": T0, "quality": 0x4000_0000u32});
    publish(PI, pi.to_string().into_bytes());
    publish("plant/area1/unknown", b"1".to_vec());
    publish(TI, b"not a reading".to_vec());

    // Sparkplug B: births name the metrics and give aliases; data uses the aliases.
    let bd_seq = metric(Some("bdSeq"), 0, T0, datatype::INT64, Sv::Long(0));
    let uptime = metric(Some("Uptime"), 1, T0, datatype::INT64, Sv::Long(100));
    publish(
        "spBv1.0/factory/NBIRTH/edge1",
        sparkplug(vec![bd_seq.clone(), uptime]),
    );
    let temp = metric(
        Some("Temperature"),
        2,
        T0 + 1,
        datatype::DOUBLE,
        Sv::Double(20.5),
    );
    publish("spBv1.0/factory/DBIRTH/edge1/plc1", sparkplug(vec![temp]));
    let mut temp = metric(None, 2, T0 + 2, datatype::DOUBLE, Sv::Double(21.0));
    temp.properties = Some(PropertySet {
        keys: vec!["Quality".into()],
        values: vec![PropertyValue {
            r#type: Some(datatype::INT32),
            value: Some(PropertyNumber::Int(64)), // OPC DA Uncertain
        }],
    });
    publish("spBv1.0/factory/DDATA/edge1/plc1", sparkplug(vec![temp]));
    let uptime = metric(None, 1, T0 + 3, datatype::INT64, Sv::Long(-5i64 as u64));
    publish("spBv1.0/factory/NDATA/edge1", sparkplug(vec![uptime]));
    // The node goes offline: its metrics and its device's are stored as Bad.
    publish("spBv1.0/factory/NDEATH/edge1", sparkplug(vec![bd_seq]));

    let deadline = Instant::now() + Duration::from_secs(20);
    let stored = loop {
        let stored: Vec<_> = [TI, PI, UPTIME, TEMP]
            .iter()
            .map(|t| recorded(&addr, t))
            .collect();
        let want = [1, 1, 3, 3];
        if stored.iter().map(Vec::len).eq(want) || Instant::now() > deadline {
            break stored;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let after = now_ms();
    let t0 = T0 as i64;

    let [(t, v, q)] = stored[0][..] else {
        panic!("{TI}: {:?}", stored[0])
    };
    assert!(
        (before..=after).contains(&t),
        "{t} not in {before}..={after}"
    );
    assert_eq!((v, q), (21.5, 0));
    assert_eq!(stored[1], [(t0, 3.25, 0x4000_0000)]);
    assert_eq!(stored[2][..2], [(t0, 100.0, 0), (t0 + 3, -5.0, 0)]);
    assert_eq!(
        stored[3][..2],
        [(t0 + 1, 20.5, 0), (t0 + 2, 21.0, 0x4000_0000)]
    );
    for s in &stored[2..] {
        let (t, v, q) = s[2];
        assert!((before..=after).contains(&t), "death at {t}");
        assert_eq!((v, q), (0.0, BAD));
    }
    // The tag not in the catalog was skipped, not created.
    let (status, _) = http(&addr, "GET", "/snapshot?tag=plant%2Farea1%2Funknown", "");
    assert_eq!(status, 404);
    let tags: Vec<Value> = serde_json::from_str(&http(&addr, "GET", "/tags", "").1).unwrap();
    assert_eq!(tags.len(), 4);

    drop(_server);
    std::fs::remove_dir_all(&dir).unwrap();
}
