//! Runs an embedded MQTT broker, a `vajradb-server` and the connector, publishes readings in
//! both styles (plain Unified Namespace JSON and Sparkplug B) and checks the server stored them
//! under the right tags, skipping a tag not in its catalog. Then checks nothing is lost when the
//! server is stopped mid-stream, when the connector is killed, and when it is stopped. And
//! runs it all secured: a TLS broker that requires a client certificate and a login, and an
//! HTTPS server that requires a token.
//!
//! The server binary must be built: `cargo test` at the workspace root builds it; alone, run
//! `cargo build -p vajradb-server` first.
#![cfg(unix)]

#[path = "../../../tests/first_lines.rs"]
mod first_lines;
use first_lines::{drain_stderr, try_first_lines};

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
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

/// Starts `program` and returns it with the first line it prints. The rest of its output is
/// read on threads (stderr printed with the test's output), so it can keep printing.
fn start(program: PathBuf, args: &[&str]) -> (Process, String) {
    start_env(program, args, &[])
}

/// [`start`] with these environment variables.
fn start_env(program: PathBuf, args: &[&str], env: &[(&str, &str)]) -> (Process, String) {
    try_start(&program, args, env).unwrap_or_else(|e| panic!("{e}"))
}

/// [`start_env`], returning [`try_first_lines`]'s error rather than panicking with it.
fn try_start(
    program: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<(Process, String), String> {
    let mut child = Command::new(program)
        .args(args)
        .envs(env.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("{}: {e}", program.display()));
    let line = try_first_lines(&mut child, 1)?.remove(0);
    let _ = drain_stderr(&mut child, &program.file_name().unwrap().to_string_lossy());
    Ok((Process(child), line))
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

/// Starts an embedded broker with `config(port)` on a free port, and returns the port once it
/// accepts connections. rumqttd binds the port it is given and cannot be handed a listener or
/// say what port it bound, so the port is found free first, and another program can take it
/// before the broker binds it: the broker's listener thread then ends (logging the error),
/// and `start` returns. So this retries on a new port, and takes a port as the broker's only
/// once it accepts connections and the broker is still running a second later (the broker
/// binds at once, so a bind that failed has ended it by then), rather than leave a test
/// talking to another program.
fn start_broker(config: impl Fn(u16) -> serde_json::Value) -> u16 {
    for _ in 0..10 {
        let port = free_port();
        let c: rumqttd::Config = serde_json::from_value(config(port)).unwrap();
        let thread = std::thread::spawn(move || {
            if let Err(e) = rumqttd::Broker::new(c).start() {
                eprintln!("embedded broker on port {port}: {e}");
            }
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !thread.is_finished() && Instant::now() < deadline {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                std::thread::sleep(Duration::from_secs(1));
                if !thread.is_finished() {
                    return port;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    panic!("no embedded broker started in 10 tries");
}

/// An embedded broker on a free port.
fn broker() -> u16 {
    start_broker(|port| {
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
        config
    })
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
    let (bin, server_bin) = binaries();
    let dir_arg = dir.to_str().unwrap();
    let (_server, line) = start(server_bin, &["--dir", dir_arg, "--listen", "127.0.0.1:0"]);
    let addr = line.strip_prefix("listening on ").unwrap().to_string();
    for tag in [TI, PI, UPTIME, TEMP] {
        let settings = json!({"tag": tag, "codec": "lossless"}).to_string();
        assert_eq!(http(&addr, "PUT", "/tags", &settings).0, 204);
    }

    let broker_arg = format!("127.0.0.1:{port}");
    let server_arg = format!("http://{addr}");
    let buffer_arg = format!("{dir_arg}-buffer");
    let (_connector, line) = start(
        bin,
        &[
            "--broker",
            &broker_arg,
            "--server",
            &server_arg,
            "--buffer",
            &buffer_arg,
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
    let health = |t: &&Value| t["tag"].as_str().unwrap().starts_with("_vajradb/");
    assert_eq!(tags.iter().filter(|t| !health(t)).count(), 4, "{tags:?}");

    drop(_server);
    std::fs::remove_dir_all(&dir).unwrap();
    drop(_connector);
    std::fs::remove_dir_all(&buffer_arg).unwrap();
}

/// The connector's and the server's binaries.
fn binaries() -> (PathBuf, PathBuf) {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_vajradb-mqtt"));
    let server = bin.with_file_name("vajradb-server");
    assert!(
        server.exists(),
        "build the server first: cargo build -p vajradb-server"
    );
    (bin, server)
}

/// A port no program listens on now: for the broker only (see [`start_broker`]).
fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

/// A broker, a server (on a port it chose, kept so it can be restarted there) with one
/// lossless tag, and the paths for a connector, in fresh directories named after `name`.
struct Setup {
    broker: String,
    addr: String,
    dir: PathBuf,
    buffer: PathBuf,
    name: String,
    tag: String,
}

impl Setup {
    fn new(name: &str) -> (Setup, Process) {
        let dir = std::env::temp_dir().join(format!("vajradb-mqtt-{name}-{}", std::process::id()));
        let buffer = dir.with_extension("buffer");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&buffer);
        let mut s = Setup {
            broker: format!("127.0.0.1:{}", broker()),
            addr: "127.0.0.1:0".to_string(),
            dir,
            buffer,
            name: name.to_string(),
            tag: format!("plant/{name}/FI-1"),
        };
        // The server takes a free port itself and says which: no other program can take it
        // between a test choosing it and the server listening.
        let (server, line) = start(
            binaries().1,
            &["--dir", s.dir.to_str().unwrap(), "--listen", &s.addr],
        );
        s.addr = line.strip_prefix("listening on ").unwrap().to_string();
        let settings = json!({"tag": s.tag, "codec": "lossless"}).to_string();
        assert_eq!(http(&s.addr, "PUT", "/tags", &settings).0, 204);
        (s, server)
    }

    /// Restarts the server on its address. The port is free again when the server is killed,
    /// so another program can listen on it in between, if only for a moment: a start that
    /// finds it in use is tried again for up to 10 seconds.
    fn server(&self) -> Process {
        let dir = self.dir.to_str().unwrap();
        let args = ["--dir", dir, "--listen", &self.addr];
        let deadline = Instant::now() + Duration::from_secs(10);
        let (p, line) = loop {
            match try_start(&binaries().1, &args, &[]) {
                Ok(started) => break started,
                Err(e) if e.contains("Address already in use") && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => panic!("{e}"),
            }
        };
        assert_eq!(line, format!("listening on {}", self.addr));
        p
    }

    /// Starts the connector and waits until it has subscribed.
    fn connector(&self, batch_ms: &str) -> Process {
        let server = format!("http://{}", self.addr);
        let args = [
            "--broker",
            &self.broker,
            "--server",
            &server,
            "--buffer",
            self.buffer.to_str().unwrap(),
            "--topic",
            "plant/#",
            "--client-id",
            &self.name,
            "--batch-ms",
            batch_ms,
        ];
        let (p, line) = start(binaries().0, &args);
        assert!(line.starts_with("subscribed"), "{line}");
        p
    }

    /// A client publishing `FI-1` readings: reading `i` is `i` at `T0 + i`.
    fn publisher(&self) -> impl Fn(u64) + use<> {
        let (host, port) = self.broker.split_once(':').unwrap();
        let options = MqttOptions::new(format!("{}-pub", self.name), host, port.parse().unwrap());
        let (client, mut connection) = rumqttc::Client::new(options, 1000);
        std::thread::spawn(move || for _ in connection.iter() {});
        let tag = self.tag.clone();
        move |i| {
            let payload = json!({"value": i, "timestamp": T0 + i}).to_string();
            client
                .publish(tag.as_str(), QoS::AtLeastOnce, false, payload)
                .unwrap()
        }
    }

    /// Waits until the server has readings `0..n`, at most 60 seconds, and checks it has them
    /// all. A reading may arrive twice (delivery is at least once), so they are counted once.
    fn expect(&self, n: u64) {
        let deadline = Instant::now() + Duration::from_secs(60);
        let got = loop {
            let mut got = recorded(&self.addr, &self.tag);
            got.dedup();
            if got.len() as u64 >= n || Instant::now() > deadline {
                break got;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        let want: Vec<_> = (0..n).map(|i| ((T0 + i) as i64, i as f64, 0)).collect();
        assert_eq!(got, want);
    }

    fn clean(self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = std::fs::remove_dir_all(&self.buffer);
    }
}

#[test]
fn every_reading_arrives_after_the_server_comes_back() {
    let (s, server) = Setup::new("cut");
    let _connector = s.connector("50");
    let publish = s.publisher();
    let mut server = Some(server);
    for i in 0..300 {
        if i == 100 {
            server = None; // Killed mid-stream.
        }
        if i == 250 {
            server = Some(s.server());
        }
        publish(i);
        std::thread::sleep(Duration::from_millis(5));
    }
    s.expect(300);
    drop(server);
    s.clean();
}

#[test]
fn every_reading_arrives_after_the_connector_is_killed() {
    let (s, _server) = Setup::new("kill");
    let mut connector = Some(s.connector("50"));
    let publish = s.publisher();
    for i in 0..300 {
        if i == 100 {
            connector = None; // SIGKILL, mid-stream: the broker keeps what follows.
        }
        if i == 200 {
            connector = Some(s.connector("50"));
        }
        publish(i);
        std::thread::sleep(Duration::from_millis(5));
    }
    s.expect(300);
    drop(connector);
    s.clean();
}

#[test]
fn a_stopped_connector_exits_0_and_loses_nothing() {
    let (s, _server) = Setup::new("stop");
    // Batches wait a minute: what the connector holds when stopped is in its buffer.
    let mut connector = s.connector("60000");
    let publish = s.publisher();
    for i in 0..100 {
        publish(i);
    }
    std::thread::sleep(Duration::from_millis(500));
    let pid = connector.0.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = connector.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "still running");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
    assert_eq!(
        recorded(&s.addr, &s.tag),
        vec![],
        "nothing was sent before the stop"
    );
    // Restarted, it sends what its buffer and the broker kept.
    let _connector = s.connector("50");
    s.expect(100);
    s.clean();
}

/// Writes a self-signed certificate for 127.0.0.1 and its key as `NAME.pem` and `NAME.key`
/// in `dir`; returns their paths.
fn certificate(dir: &std::path::Path, name: &str) -> (String, String) {
    let c = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let (cert, key) = (
        dir.join(format!("{name}.pem")),
        dir.join(format!("{name}.key")),
    );
    std::fs::write(&cert, c.cert.pem()).unwrap();
    std::fs::write(&key, c.signing_key.serialize_pem()).unwrap();
    let s = |p: PathBuf| p.to_str().unwrap().to_string();
    (s(cert), s(key))
}

fn sha256_hex(s: &str) -> String {
    use std::fmt::Write;
    let d = ring_sha256(s.as_bytes());
    d.iter().fold(String::new(), |mut h, b| {
        write!(h, "{b:02x}").unwrap();
        h
    })
}

fn ring_sha256(data: &[u8]) -> Vec<u8> {
    aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, data)
        .as_ref()
        .to_vec()
}

#[test]
fn a_tls_broker_with_a_login_and_an_https_server_with_tokens() {
    let dir = std::env::temp_dir().join(format!("vajradb-mqtt-tls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let d = |f: &str| dir.join(f).to_str().unwrap().to_string();
    let (broker_cert, broker_key) = certificate(&dir, "broker");
    let (client_cert, client_key) = certificate(&dir, "client");
    let (server_cert, server_key) = certificate(&dir, "server");

    // The broker: TLS, a client certificate signed by `client` (here, itself), and a login.
    let port = start_broker(|port| {
        let connections = json!({
            "connection_timeout_ms": 60000,
            "max_payload_size": 1048576,
            "max_inflight_count": 100,
            "dynamic_filters": true,
            "auth": {"historian": "broker-pass", "publisher": "pub-pass"}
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
                "name": "v4-tls",
                "listen": format!("127.0.0.1:{port}"),
                "next_connection_delay_ms": 1,
                "tls": {"capath": client_cert, "certpath": broker_cert, "keypath": broker_key},
                "connections": connections
            }},
            "connections": connections
        });
        config
    });

    // The server: HTTPS, and a token per role the test needs.
    let (write, admin) = ("w".repeat(64), "a".repeat(64));
    let tokens = format!(
        "{} write mqtt\n{} admin test\n",
        sha256_hex(&write),
        sha256_hex(&admin)
    );
    std::fs::write(dir.join("tokens"), tokens).unwrap();
    std::fs::write(dir.join("write.token"), format!("{write}\n")).unwrap();
    let (bin, server_bin) = binaries();
    let (_server, line) = start(
        server_bin,
        &[
            "--dir",
            &d("data"),
            "--listen",
            "127.0.0.1:0",
            "--tokens",
            &d("tokens"),
            "--tls-cert",
            &server_cert,
            "--tls-key",
            &server_key,
            // In seconds: the connector reads the unit and converts its milliseconds.
            "--unit",
            "s",
        ],
    );
    let base = format!("https://{}", line.strip_prefix("listening on ").unwrap());
    let ca = ureq::tls::Certificate::from_pem(&std::fs::read(&server_cert).unwrap()).unwrap();
    let roots = ureq::tls::RootCerts::Specific(std::sync::Arc::new(vec![ca]));
    let https: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(ureq::tls::TlsConfig::builder().root_certs(roots).build())
        .http_status_as_error(false)
        .build()
        .into();
    let put = https
        .put(format!("{base}/tags"))
        .header("Authorization", format!("Bearer {admin}"))
        .header("Content-Type", "application/json")
        .send(json!({"tag": TI, "codec": "lossless"}).to_string())
        .unwrap();
    assert_eq!(put.status().as_u16(), 204);

    // The connector: the password from the environment, the token from a file.
    let broker_arg = format!("127.0.0.1:{port}");
    let (_connector, line) = start_env(
        bin,
        &[
            "--broker",
            &broker_arg,
            "--ca",
            &broker_cert,
            "--cert",
            &client_cert,
            "--key",
            &client_key,
            "--username",
            "historian",
            "--server",
            &base,
            "--server-ca",
            &server_cert,
            "--token-file",
            &d("write.token"),
            "--buffer",
            &d("buffer"),
            "--topic",
            "plant/#",
            "--batch-ms",
            "100",
        ],
        &[("VAJRADB_MQTT_PASSWORD", "broker-pass")],
    );
    assert!(line.starts_with("subscribed"), "{line}");

    let publisher = |password: &str| {
        let mut options = MqttOptions::new("tls-publisher", "127.0.0.1", port);
        options.set_transport(rumqttc::Transport::tls_with_config(
            rumqttc::TlsConfiguration::Simple {
                ca: std::fs::read(&broker_cert).unwrap(),
                alpn: None,
                client_auth: Some((
                    std::fs::read(&client_cert).unwrap(),
                    std::fs::read(&client_key).unwrap(),
                )),
            },
        ));
        options.set_credentials("publisher", password);
        rumqttc::Client::new(options, 100)
    };
    // The broker refuses a wrong password, so the connector's login is what let it in.
    let (_, mut refused) = publisher("wrong");
    let first = refused
        .iter()
        .find(|e| !matches!(e, Ok(rumqttc::Event::Outgoing(_))));
    assert!(matches!(first, Some(Err(_))), "{first:?}");

    let (client, mut connection) = publisher("pub-pass");
    std::thread::spawn(move || for _ in connection.iter() {});
    let reading = json!({"value": 7.5, "timestamp": T0 + 999});
    client
        .publish(TI, QoS::AtLeastOnce, false, reading.to_string())
        .unwrap();

    let path = format!(
        "{base}/recorded?tag={}&start=0&end=9999999999999",
        TI.replace('/', "%2F")
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let stored = loop {
        let mut answer = https
            .get(&path)
            .header("Authorization", format!("Bearer {write}"))
            .call()
            .unwrap();
        let points: Vec<Value> = answer.body_mut().read_json().unwrap_or_default();
        if !points.is_empty() || Instant::now() > deadline {
            break points;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // T0 + 999 ms is T0 / 1000 s, rounded down.
    assert_eq!(stored, [json!({"t": T0 / 1000, "v": 7.5, "q": 0})]);
    // A write token may not define the health tags: they are skipped, the readings stored.
    let tags: Vec<Value> = (https.get(format!("{base}/tags")))
        .header("Authorization", format!("Bearer {write}"))
        .call()
        .unwrap()
        .body_mut()
        .read_json()
        .unwrap();
    assert_eq!(tags.len(), 1, "{tags:?}");
    drop(_connector);
    drop(_server);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_second_connector_on_one_buffer_exits_naming_it() {
    let dir = std::env::temp_dir().join(format!("vajradb-mqtt-lock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let held = vajradb_connect::Buffer::open(&dir, 1 << 20).unwrap();
    // It stops at the buffer, before reaching for the broker or the server.
    let out = Command::new(env!("CARGO_BIN_EXE_vajradb-mqtt"))
        .args(["--buffer", dir.to_str().unwrap()])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains(dir.to_str().unwrap()) && err.contains("another process"),
        "{err}"
    );
    drop(held);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A TCP proxy from a free port to `to`, and a switch: while it is off, every connection
/// through it is closed and new ones are closed as they come, as a broker that is down.
fn proxy(to: String) -> (u16, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let up = std::sync::Arc::new(AtomicBool::new(true));
    let on = up.clone();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            if !on.load(Relaxed) {
                continue; // Dropped: closed.
            }
            let Ok(broker) = TcpStream::connect(&to) else {
                continue;
            };
            let pipes = [
                (client.try_clone().unwrap(), broker.try_clone().unwrap()),
                (broker, client),
            ];
            for (mut from, mut into) in pipes {
                let on = on.clone();
                std::thread::spawn(move || {
                    from.set_read_timeout(Some(Duration::from_millis(50)))
                        .unwrap();
                    let mut buf = [0; 8192];
                    while on.load(Relaxed) {
                        match from.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) if into.write_all(&buf[..n]).is_ok() => {}
                            Ok(_) => break,
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                            Err(_) => break,
                        }
                    }
                    let _ = from.shutdown(std::net::Shutdown::Both);
                    let _ = into.shutdown(std::net::Shutdown::Both);
                });
            }
        }
    });
    (port, up)
}

#[test]
fn the_connector_writes_its_health_tags_through_outages() {
    use std::sync::atomic::Ordering::Relaxed;
    let (s, server) = Setup::new("health");
    let (port, broker_up) = proxy(s.broker.clone());
    let broker = format!("127.0.0.1:{port}");
    let server_url = format!("http://{}", s.addr);
    let args = [
        "--broker",
        &broker,
        "--server",
        &server_url,
        "--buffer",
        s.buffer.to_str().unwrap(),
        "--topic",
        "plant/#",
        "--client-id",
        &s.name,
        "--batch-ms",
        "50",
        "--name",
        "mqtt-health",
        "--health-ms",
        "200",
    ];
    let (_connector, line) = start(binaries().0, &args);
    assert!(line.starts_with("subscribed"), "{line}");
    let h = |tag: &str| format!("_vajradb/connector/mqtt-health/{tag}");
    // Waits until `tag`'s points include one `want` accepts, at most 30 seconds; returns them.
    let until = |tag: &str, want: &dyn Fn(&(i64, f64, u32)) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let got = recorded(&s.addr, &h(tag));
            if got.iter().any(want) {
                return got;
            }
            assert!(Instant::now() < deadline, "{tag}: {got:?}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let publish = s.publisher();
    for i in 0..20 {
        publish(i);
    }
    s.expect(20);
    let t0 = now_ms();
    until("broker/connected", &|p| p.1 == 1.0 && p.2 == 0);
    until("readings/received", &|p| p.1 == 20.0);
    until("readings/sent", &|p| p.1 >= 20.0);
    until("last_send_time", &|p| p.1 * 1000.0 >= (t0 - 5000) as f64);
    for tag in [
        "readings/dropped",
        "readings/skipped",
        "readings/rejected",
        "readings/unreadable",
        "buffer/bytes",
        "process/cpu_seconds",
    ] {
        until(tag, &|_| true);
    }
    until("process/resident_memory_bytes", &|p| p.1 > 1e6);

    // The broker goes: the connector says so, Bad; and when it is back, connected again.
    broker_up.store(false, Relaxed);
    let down = until("broker/connected", &|p| p.1 == 0.0 && p.2 == 0x8005_0000);
    let down_at = down.iter().find(|p| p.1 == 0.0).unwrap().0;
    broker_up.store(true, Relaxed);
    until("broker/connected", &|p| {
        p.0 > down_at && p.1 == 1.0 && p.2 == 0
    });

    // The server goes: health keeps being written, to the buffer, and arrives once it is back,
    // showing the readings that waited and how long.
    drop(server);
    let cut = now_ms();
    for i in 20..40 {
        publish(i);
    }
    std::thread::sleep(Duration::from_secs(2));
    let back = now_ms();
    let _server = s.server();
    s.expect(40);
    let during = |p: &(i64, f64, u32)| p.0 > cut && p.0 < back;
    until("buffer/readings", &|p| during(p) && p.1 >= 20.0);
    until("buffer/oldest_age_seconds", &|p| during(p) && p.1 > 0.5);
    until("readings/received", &|p| p.1 == 40.0);
    s.clean();
}

#[test]
fn a_start_that_fails_says_how_the_program_ended_and_what_it_logged() {
    let script = [
        "-c",
        "echo started; echo 'Address already in use' >&2; exit 3",
    ];
    // Asked for two lines it prints one, then stdout ends.
    let mut child = Command::new("/bin/sh")
        .args(script)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let e = try_first_lines(&mut child, 2).unwrap_err();
    assert!(e.contains(r#"read ["started"]"#), "{e}");
    assert!(e.contains("exit status: 3"), "{e}");
    assert!(e.contains("Address already in use"), "{e}");
}
