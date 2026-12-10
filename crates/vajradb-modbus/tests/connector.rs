//! Runs a Modbus TCP device in-process (tokio-modbus's server over a register table), a
//! `vajradb-server` and the connector, and checks the server stores every data type and word
//! order under the right tags, read in as few requests as Modbus allows; that a stopped device's
//! tags turn Bad once and recover; that SIGHUP rereads the map and SIGTERM stops it cleanly;
//! and that Modbus RTU works over a pseudo-terminal pair.
//!
//! The server binary must be built: `cargo test` at the workspace root builds it; alone, run
//! `cargo build -p vajradb-server` first.
#![cfg(unix)]

#[path = "../../../tests/first_lines.rs"]
mod first_lines;
use first_lines::{drain_stderr, first_lines};

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio_modbus::{ExceptionCode, Request, Response};

/// A child process and the lines it writes to stderr, killed when dropped so a failed test
/// leaves none behind.
struct Process(Child, Receiver<String>);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Process {
    /// Waits until the process writes a line containing `text` to stderr, at most 30 seconds.
    fn logs(&self, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.1.recv_timeout(left) {
                Ok(line) if line.contains(text) => return,
                Ok(_) => {}
                Err(e) => panic!("waiting for {text:?} on stderr: {e}"),
            }
        }
    }
}

/// Starts `program` and returns it with the first line it prints. The rest of its output is
/// read on threads (stderr printed with the test's output), so it can keep printing.
fn start(program: &Path, args: &[&str]) -> (Process, String) {
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("{}: {e}", program.display()));
    let line = first_lines(&mut child, 1).remove(0);
    let name = program.file_name().unwrap().to_string_lossy();
    let stderr = drain_stderr(&mut child, &name);
    (Process(child, stderr), line)
}

/// A listener on `127.0.0.1:port` (any free port for 0). std sets `SO_REUSEADDR`, so a port
/// a device just closed can be listened on again at once. A port in use is tried again for
/// up to 10 seconds: once a test has a port, only another program listening on it in the
/// moment it is closed and opened again can take it.
fn listen(port: u16) -> TcpListener {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(l) => {
                l.set_nonblocking(true).unwrap();
                return l;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => panic!("listening on port {port}: {e}"),
        }
    }
}

/// The API token the test server accepts (as admin), and the connector sends.
const TOKEN: &str = "modbus-connector-test-token";
/// A write token the test server accepts for tags under `m/` only.
const LIMITED: &str = "modbus-connector-limited-token";

/// Sends an HTTP request with `token`, if any, and returns the status and the body.
fn http_as(token: Option<&str>, addr: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    let mut s = TcpStream::connect(addr).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         {auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answer = String::new();
    s.read_to_string(&mut answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    (head[9..12].parse().unwrap(), body.to_string())
}

/// The points stored for `tag` in the 10 minutes from `t0`, as (t, v, q).
fn recorded(addr: &str, tag: &str, t0: i64) -> Vec<(i64, f64, u32)> {
    let path = format!(
        "/recorded?tag={}&start={t0}&end={}",
        tag.replace('/', "%2F"),
        t0 + 600_000
    );
    let (status, body) = http_as(Some(TOKEN), addr, "GET", &path, "");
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

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// The connector's and the server's binaries.
fn binaries() -> (PathBuf, PathBuf) {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_vajradb-modbus"));
    let server = bin.with_file_name("vajradb-server");
    assert!(
        server.exists(),
        "build the server first: cargo build -p vajradb-server"
    );
    (bin, server)
}

const GOOD: u32 = 0;
const BAD_NO_ANSWER: u32 = 0x8005_0000;
const BAD_EXCEPTION: u32 = 0x808B_0000;

/// A device's four tables (100 entries each; reads past them get IllegalDataAddress), and
/// every read it was sent, as (function code, address, count).
#[derive(Default)]
struct Table {
    coils: Vec<bool>,
    discretes: Vec<bool>,
    inputs: Vec<u16>,
    holding: Vec<u16>,
    reads: Vec<(u8, u16, u16)>,
}

#[derive(Clone)]
struct Device(Arc<Mutex<Table>>);

fn slice<T: Clone>(v: &[T], at: u16, n: u16) -> Result<Vec<T>, ExceptionCode> {
    let (at, n) = (usize::from(at), usize::from(n));
    v.get(at..at + n)
        .map(<[T]>::to_vec)
        .ok_or(ExceptionCode::IllegalDataAddress)
}

impl tokio_modbus::server::Service for Device {
    type Request = Request<'static>;
    type Response = Response;
    type Exception = ExceptionCode;
    type Future = std::future::Ready<Result<Response, ExceptionCode>>;

    fn call(&self, req: Request<'static>) -> Self::Future {
        let mut t = self.0.lock().unwrap();
        let answer = match req {
            Request::ReadCoils(a, n) => {
                t.reads.push((1, a, n));
                slice(&t.coils, a, n).map(Response::ReadCoils)
            }
            Request::ReadDiscreteInputs(a, n) => {
                t.reads.push((2, a, n));
                slice(&t.discretes, a, n).map(Response::ReadDiscreteInputs)
            }
            Request::ReadHoldingRegisters(a, n) => {
                t.reads.push((3, a, n));
                slice(&t.holding, a, n).map(Response::ReadHoldingRegisters)
            }
            Request::ReadInputRegisters(a, n) => {
                t.reads.push((4, a, n));
                slice(&t.inputs, a, n).map(Response::ReadInputRegisters)
            }
            _ => Err(ExceptionCode::IllegalFunction),
        };
        std::future::ready(answer)
    }
}

impl Device {
    /// A device with the values the map in [`MAP`] reads.
    fn new() -> Device {
        let mut t = Table {
            coils: vec![false; 100],
            discretes: vec![false; 100],
            inputs: vec![0; 100],
            holding: vec![0; 100],
            reads: vec![],
        };
        t.coils[0] = true;
        t.discretes[3] = true;
        t.inputs[0] = 60000;
        t.inputs[1] = (-300i16) as u16;
        let words = |v: u32| [(v >> 16) as u16, v as u16];
        let mut put = |at: usize, v: u32| {
            let [hi, lo] = words(v);
            t.holding[at..at + 4].copy_from_slice(&[hi, lo, lo, hi]);
        };
        put(10, 4_000_000_000);
        put(14, (-70_000i32) as u32);
        put(18, 21.5f32.to_bits());
        put(22, (-1.25f32).to_bits());
        t.holding[26] = 655;
        t.holding[27] = 7;
        t.holding[28] = 42;
        Device(Arc::new(Mutex::new(t)))
    }
}

/// The map's tag lines (device `plc`), and what each stores; `m/refused` is beyond the
/// device's table and `m/unknown` is not in the catalog.
const MAP: &str = "\
plc\tcoil\t0\tbool\tm/coil
plc\tdiscrete\t3\tbool\tm/discrete
plc\tinput\t0\tu16\tm/u16
plc\tinput\t1\ti16\tm/i16
plc\tholding\t10\tu32\tm/u32
plc\tholding\t12\tu32-swap\tm/u32-swap
plc\tholding\t14\ti32\tm/i32
plc\tholding\t16\ti32-swap\tm/i32-swap
plc\tholding\t18\tf32\tm/f32
plc\tholding\t20\tf32-swap\tm/f32-swap
plc\tholding\t22\tf32\tm/f32-negative
plc\tholding\t24\tf32-swap\tm/f32-negative-swap
plc\tholding\t26\tu16\t0.1\t-40\tm/scaled
plc\tholding\t27\tbool\tm/register-bool
plc\tholding\t28\tu16\tm/unknown
plc\tholding\t200\tu16\tm/refused
";

const VALUES: [(&str, f64); 15] = [
    ("m/coil", 1.0),
    ("m/discrete", 1.0),
    ("m/u16", 60000.0),
    ("m/i16", -300.0),
    ("m/u32", 4e9),
    ("m/u32-swap", 4e9),
    ("m/i32", -70000.0),
    ("m/i32-swap", -70000.0),
    ("m/f32", 21.5),
    ("m/f32-swap", 21.5),
    ("m/f32-negative", -1.25),
    ("m/f32-negative-swap", -1.25),
    ("m/scaled", 25.5),
    ("m/register-bool", 1.0),
    ("m/refused", 0.0),
];

/// A Modbus TCP device on `127.0.0.1:port` (any free port for 0), serving `device` on a
/// thread of its own until dropped; dropping it closes its connections and its port.
struct TcpDevice {
    port: u16,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TcpDevice {
    fn start(port: u16, device: Device) -> TcpDevice {
        // Listening before the thread starts, so connections wait in the backlog meanwhile.
        let listener = listen(port);
        let port = listener.local_addr().unwrap().port();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                let server = tokio_modbus::server::tcp::Server::new(listener);
                let on_connected = |stream, addr| {
                    let device = device.clone();
                    async move {
                        tokio_modbus::server::tcp::accept_tcp_connection(stream, addr, |_| {
                            Ok(Some(device.clone()))
                        })
                    }
                };
                let stopped = async move {
                    let _ = stopped.await;
                };
                server
                    .serve_until(&on_connected, |_| {}, stopped)
                    .await
                    .unwrap();
            });
        });
        TcpDevice {
            port,
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for TcpDevice {
    fn drop(&mut self) {
        let _ = self.stop.take().unwrap().send(());
        let _ = self.thread.take().unwrap().join();
    }
}

/// A `vajradb-server` requiring a token, with lossless tags for every tag in [`VALUES`] and
/// `m/added`, and a map file, in fresh directories named after `name`.
struct Setup {
    addr: String,
    dir: PathBuf,
    map: PathBuf,
}

impl Setup {
    fn new(name: &str) -> (Setup, Process) {
        let dir =
            std::env::temp_dir().join(format!("vajradb-modbus-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Setup {
            addr: String::new(),
            map: dir.join("map.tsv"),
            dir,
        };
        let hex = |token: &str| -> String {
            let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, token.as_bytes());
            hash.as_ref().iter().map(|b| format!("{b:02x}")).collect()
        };
        let tokens = s.dir.join("tokens");
        let lines = format!(
            "{} admin test\n{} write:m/ limited\n",
            hex(TOKEN),
            hex(LIMITED)
        );
        std::fs::write(&tokens, lines).unwrap();
        std::fs::write(s.dir.join("token"), TOKEN).unwrap();
        std::fs::write(s.dir.join("limited"), LIMITED).unwrap();
        let data = s.dir.join("data");
        let args = [
            "--dir",
            data.to_str().unwrap(),
            "--listen",
            "127.0.0.1:0",
            "--tokens",
            tokens.to_str().unwrap(),
        ];
        // The server takes a free port itself and says which: no other program can take it
        // between a test choosing it and the server listening.
        let (server, line) = start(&binaries().1, &args);
        s.addr = line.strip_prefix("listening on ").unwrap().to_string();
        let tags = VALUES.iter().map(|(t, _)| *t).chain(["m/added"]);
        for tag in tags {
            let settings = json!({"tag": tag, "codec": "lossless"}).to_string();
            let put = http_as(Some(TOKEN), &s.addr, "PUT", "/tags", &settings);
            assert_eq!(put.0, 204);
        }
        (s, server)
    }

    /// Writes the map: device `plc` on `link`, polled every 100 ms, and `tags`.
    fn write_map(&self, link: &str, tags: &str) {
        let text = format!("# device\tname\tlink\tunit\tms\ndevice\tplc\t{link}\t1\t100\n{tags}");
        std::fs::write(&self.map, text).unwrap();
    }

    /// Starts the connector and checks the line it prints first.
    fn connector(&self, first: &str) -> Process {
        let server = format!("http://{}", self.addr);
        let token = self.dir.join("token");
        let buffer = self.dir.join("buffer");
        let args = [
            "--token-file",
            token.to_str().unwrap(),
            "--server",
            &server,
            "--map",
            self.map.to_str().unwrap(),
            "--buffer",
            buffer.to_str().unwrap(),
            "--timeout-ms",
            "200",
            "--batch-ms",
            "50",
        ];
        let (p, line) = start(&binaries().0, &args);
        assert_eq!(line, first);
        p
    }

    /// Waits until `tag` has a point from `t0` on that `want` accepts, at most 30 seconds, and
    /// returns the points up to it; panics if none comes.
    fn until(
        &self,
        tag: &str,
        t0: i64,
        want: impl Fn(&(i64, f64, u32)) -> bool,
    ) -> Vec<(i64, f64, u32)> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let got = recorded(&self.addr, tag, t0);
            if let Some(i) = got.iter().position(&want) {
                return got[..=i].to_vec();
            }
            assert!(Instant::now() < deadline, "{tag}: got {got:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Sends `signal` (`HUP`, `TERM`) to `p`.
fn signal(p: &Process, signal: &str) {
    let pid = p.0.id().to_string();
    let sent = Command::new("kill")
        .args([&format!("-{signal}"), &pid])
        .status();
    assert!(sent.unwrap().success());
}

/// Checks every tag in [`VALUES`] gets its value, Good, at a poll time from `t0` on (and
/// `m/refused` one Bad reading).
fn check_values(s: &Setup, t0: i64) {
    for (tag, v) in VALUES {
        let points = s.until(tag, t0, |_| true);
        let (t, got, q) = points[0];
        assert!(t >= t0 && t <= now_ms(), "{tag}: time {t}");
        if tag == "m/refused" {
            assert_eq!((got, q), (0.0, BAD_EXCEPTION), "{tag}");
        } else {
            assert!((got - v).abs() < 1e-9, "{tag}: {got} is not {v}");
            assert_eq!(q, GOOD, "{tag}");
        }
    }
}

#[test]
fn every_type_and_word_order_is_stored_under_its_tag() {
    let (s, _server) = Setup::new("types");
    let device = Device::new();
    let tcp = TcpDevice::start(0, device.clone());
    s.write_map(&format!("tcp:127.0.0.1:{}", tcp.port), MAP);
    let t0 = now_ms();
    let _connector = s.connector("polling 16 tags on 1 devices");
    check_values(&s, t0);
    // Polled every 100 ms: more readings come, and the refused register stays one Bad reading.
    let deadline = Instant::now() + Duration::from_secs(30);
    while recorded(&s.addr, "m/u16", t0).len() < 3 {
        assert!(Instant::now() < deadline, "fewer than 3 polls in 30 s");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(recorded(&s.addr, "m/refused", t0).len(), 1);
    assert_eq!(recorded(&s.addr, "m/unknown", t0), []);
    // Neighbouring registers are read together: one read per run, the gaps never read.
    let reads = device.0.lock().unwrap().reads.clone();
    for read in [(1, 0, 1), (2, 3, 1), (4, 0, 2), (3, 10, 19), (3, 200, 1)] {
        assert!(reads.contains(&read), "{read:?} not in {reads:?}");
    }
    let distinct: std::collections::HashSet<_> = reads.iter().collect();
    assert_eq!(distinct.len(), 5, "{distinct:?}");
    let _ = std::fs::remove_dir_all(&s.dir);
}

/// Listens on `port` and closes each connection unanswered, as a device that is gone would,
/// until `n` have come; panics if they have not after 30 seconds.
fn close_unanswered(port: u16, n: usize) {
    let listener = listen(port);
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut closed = 0;
    while closed < n {
        match listener.accept() {
            Ok(_) => closed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "{closed} connections of {n}");
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("{e}"),
        }
    }
}

#[test]
fn a_stopped_device_turns_bad_once_then_recovers() {
    let (s, _server) = Setup::new("bad");
    let tcp = TcpDevice::start(0, Device::new());
    let port = tcp.port;
    s.write_map(&format!("tcp:127.0.0.1:{port}"), MAP);
    let t0 = now_ms();
    let _connector = s.connector("polling 16 tags on 1 devices");
    s.until("m/f32", t0, |p| p.2 == GOOD);
    drop(tcp);
    // A reading carries its poll's start time, so the Bad one can predate the drop: the checks
    // below go by the order of the readings, not by the clock.
    for (tag, _) in VALUES {
        s.until(tag, t0, |p| p.2 == BAD_NO_ANSWER);
    }
    // Five more polls with no answer, its port closing every connection: each tag's readings
    // still end in one Bad reading, not one per poll.
    close_unanswered(port, 5);
    let mut bad_at = std::collections::HashMap::new();
    for (tag, _) in VALUES {
        let points = recorded(&s.addr, tag, t0);
        let bad = points.iter().rev().take_while(|p| p.2 == BAD_NO_ANSWER);
        assert_eq!(bad.count(), 1, "{tag}: {points:?}");
        let (t, v, _) = *points.last().unwrap();
        assert_eq!(v, 0.0, "{tag}");
        bad_at.insert(tag, t);
    }
    // Back on the same port: Good again, after the Bad reading.
    let _tcp = TcpDevice::start(port, Device::new());
    let points = s.until("m/f32", bad_at["m/f32"], |p| p.2 == GOOD);
    assert_eq!(points.first().unwrap().2, BAD_NO_ANSWER, "{points:?}");
    assert_eq!(points.last().unwrap().1, 21.5);
    // The refused register goes on being refused: Bad (an exception), not Good.
    let refused = s.until("m/refused", bad_at["m/refused"], |p| p.2 == BAD_EXCEPTION);
    assert_eq!(refused.len(), 2, "{refused:?}");
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[test]
fn sighup_rereads_the_map_and_sigterm_stops() {
    let (s, _server) = Setup::new("reload");
    let tcp = TcpDevice::start(0, Device::new());
    let link = format!("tcp:127.0.0.1:{}", tcp.port);
    s.write_map(&link, "plc\tinput\t0\tu16\tm/u16\n");
    let t0 = now_ms();
    let mut connector = s.connector("polling 1 tags on 1 devices");
    s.until("m/u16", t0, |_| true);
    // A tag added, one removed.
    s.write_map(&link, "plc\tholding\t28\tu16\tm/added\n");
    signal(&connector, "HUP");
    connector.logs("reloaded");
    let added = s.until("m/added", t0, |_| true);
    assert_eq!((added[0].1, added[0].2), (42.0, GOOD));
    // The old map's polls stop before the new one's start, and its readings are sent first:
    // three polls of the new map on, none of the old one's is later than the new one's first.
    let first = added[0].0;
    let deadline = Instant::now() + Duration::from_secs(30);
    while recorded(&s.addr, "m/added", t0).len() < 3 {
        assert!(Instant::now() < deadline, "fewer than 3 polls in 30 s");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(recorded(&s.addr, "m/u16", first + 1), []);
    // A map that does not parse is refused; the one before is kept.
    std::fs::write(&s.map, "plc\tholding\t28\tu99\tm/added\n").unwrap();
    signal(&connector, "HUP");
    connector.logs("keeping the map as it was");
    let kept = now_ms();
    s.until("m/added", kept, |_| true);
    // SIGTERM: exits 0 soon.
    signal(&connector, "TERM");
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = connector.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "still running");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[test]
fn rtu_over_a_serial_line() {
    use tokio_serial::SerialPort;
    let (s, _server) = Setup::new("rtu");
    // A pseudo-terminal pair: the device serves the master end; the connector opens the
    // other end by its path, as it would a serial port.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (master, slave) = rt
        .block_on(async { tokio_serial::SerialStream::pair() })
        .unwrap();
    let path = slave.name().unwrap();
    let device = Device::new();
    let serving = device.clone();
    std::thread::spawn(move || {
        rt.block_on(tokio_modbus::server::rtu::Server::new(master).serve_forever(serving))
    });
    s.write_map(&format!("rtu:{path}:19200:8E1"), MAP);
    let t0 = now_ms();
    let _connector = s.connector("polling 16 tags on 1 devices");
    check_values(&s, t0);
    // Kept open until here: with no end open, the master end reads as hung up.
    drop(slave);
    let _ = std::fs::remove_dir_all(&s.dir);
}

/// A map of bits, byte-swapped and 64-bit values (device `plc`), the registers holding them
/// from address 0 (holding, then input), and the value each tag stores.
const WIDE_MAP: &str = "\
plc\tholding\t0\tbool.0\tw/bit0
plc\tholding\t0\tbool.1\tw/bit1
plc\tholding\t0\tbool.15\tw/bit15
plc\tholding\t1\tu16-byteswap\tw/u16-byteswap
plc\tholding\t2\ti16-byteswap\tw/i16-byteswap
plc\tholding\t3\tf32-byteswap\tw/f32-byteswap
plc\tholding\t5\tf32-swap-byteswap\tw/f32-swap-byteswap
plc\tholding\t7\tu32-byteswap\tw/u32-byteswap
plc\tholding\t10\tu64\tw/u64
plc\tholding\t14\tu64-swap\tw/u64-swap
plc\tholding\t18\ti64\tw/i64
plc\tholding\t22\ti64-swap-byteswap\tw/i64-swap-byteswap
plc\tholding\t26\tf64\tw/f64
plc\tholding\t30\tf64-swap\tw/f64-swap
plc\tholding\t34\tf64-byteswap\tw/f64-byteswap
plc\tholding\t38\tu64\tw/u64-beyond-2^53
plc\tinput\t0\tbool.3\tw/input-bit3
";

const WIDE_VALUES: [(&str, f64); 17] = [
    ("w/bit0", 1.0),
    ("w/bit1", 0.0),
    ("w/bit15", 1.0),
    ("w/u16-byteswap", 4660.0),
    ("w/i16-byteswap", -300.0),
    ("w/f32-byteswap", 21.5),
    ("w/f32-swap-byteswap", 21.5),
    ("w/u32-byteswap", 4e9),
    ("w/u64", 1_234_567_890_123.0),
    ("w/u64-swap", 1_234_567_890_123.0),
    ("w/i64", -1_234_567_890_123.0),
    ("w/i64-swap-byteswap", -1_234_567_890_123.0),
    ("w/f64", -1234.5678),
    ("w/f64-swap", -1234.5678),
    ("w/f64-byteswap", -1234.5678),
    // 2^53 + 1 is stored as the nearest f64, 2^53.
    ("w/u64-beyond-2^53", 9_007_199_254_740_992.0),
    ("w/input-bit3", 1.0),
];

/// A device holding the registers [`WIDE_MAP`] reads.
fn wide_device() -> Device {
    let mut holding = vec![0u16; 100];
    let words = |v: u64| {
        [
            (v >> 48) as u16,
            (v >> 32) as u16,
            (v >> 16) as u16,
            v as u16,
        ]
    };
    let lo_first = |v: u64| {
        let mut w = words(v);
        w.reverse();
        w
    };
    let bytes = |w: [u16; 4]| w.map(u16::swap_bytes);
    holding[0] = 0x8005;
    holding[1] = 0x3412;
    holding[2] = (-300i16 as u16).swap_bytes();
    holding[3..5].copy_from_slice(&[0xAC41, 0x0000]);
    holding[5..7].copy_from_slice(&[0x0000, 0xAC41]);
    holding[7..9].copy_from_slice(&[0x6BEE, 0x0028]);
    let n = 1_234_567_890_123u64;
    holding[10..14].copy_from_slice(&words(n));
    holding[14..18].copy_from_slice(&lo_first(n));
    holding[18..22].copy_from_slice(&words(n.wrapping_neg()));
    holding[22..26].copy_from_slice(&bytes(lo_first(n.wrapping_neg())));
    let f = (-1234.5678f64).to_bits();
    holding[26..30].copy_from_slice(&words(f));
    holding[30..34].copy_from_slice(&lo_first(f));
    holding[34..38].copy_from_slice(&bytes(words(f)));
    holding[38..42].copy_from_slice(&words((1 << 53) + 1));
    let mut inputs = vec![0u16; 100];
    inputs[0] = 0b1000;
    Device(Arc::new(Mutex::new(Table {
        coils: vec![false; 100],
        discretes: vec![false; 100],
        inputs,
        holding,
        reads: vec![],
    })))
}

/// Defines every tag of [`WIDE_VALUES`], lossless, on `s`'s server.
fn define_wide_tags(s: &Setup) {
    for (tag, _) in WIDE_VALUES {
        let settings = json!({"tag": tag, "codec": "lossless"}).to_string();
        assert_eq!(
            http_as(Some(TOKEN), &s.addr, "PUT", "/tags", &settings).0,
            204
        );
    }
}

/// Checks every tag of [`WIDE_VALUES`] gets its value, Good, from `t0` on.
fn check_wide_values(s: &Setup, t0: i64) {
    for (tag, v) in WIDE_VALUES {
        let (_, got, q) = s.until(tag, t0, |_| true)[0];
        assert_eq!((got, q), (v, GOOD), "{tag}");
    }
}

#[test]
fn bits_byte_swapped_and_64_bit_values_are_stored_under_their_tags() {
    let (s, _server) = Setup::new("wide");
    define_wide_tags(&s);
    let device = wide_device();
    let tcp = TcpDevice::start(0, device.clone());
    s.write_map(&format!("tcp:127.0.0.1:{}", tcp.port), WIDE_MAP);
    let t0 = now_ms();
    let _connector = s.connector("polling 17 tags on 1 devices");
    check_wide_values(&s, t0);
    // One read for the holding registers, a 64-bit value whole in it, and one for the input.
    let reads = device.0.lock().unwrap().reads.clone();
    let distinct: std::collections::HashSet<_> = reads.iter().collect();
    let want = [(3, 0, 9), (3, 10, 32), (4, 0, 1)];
    assert_eq!(distinct, want.iter().collect(), "{reads:?}");
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[test]
fn rtu_over_tcp() {
    let (s, _server) = Setup::new("rtutcp");
    // tokio-modbus's RTU-over-TCP server: RTU frames, CRC and all, on each TCP connection, as
    // a serial-to-Ethernet converter passes them; a Modbus TCP request would not decode.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let device = Device::new();
    let serving = device.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let server = tokio_modbus::server::rtu_over_tcp::Server::new(listener);
            let on_connected = |stream, addr| {
                let device = serving.clone();
                async move {
                    tokio_modbus::server::rtu_over_tcp::accept_tcp_connection(stream, addr, |_| {
                        Ok(Some(device.clone()))
                    })
                }
            };
            server.serve(&on_connected, |_| {}).await
        })
    });
    s.write_map(&format!("rtutcp:127.0.0.1:{port}"), MAP);
    let t0 = now_ms();
    let _connector = s.connector("polling 16 tags on 1 devices");
    check_values(&s, t0);
    assert!(device.0.lock().unwrap().reads.contains(&(3, 10, 19)));
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[test]
fn the_connector_writes_its_health_tags() {
    let (s, _server) = Setup::new("health");
    let tcp = TcpDevice::start(0, Device::new());
    let port = tcp.port;
    s.write_map(&format!("tcp:127.0.0.1:{port}"), MAP);
    let t0 = now_ms();
    let server = format!("http://{}", s.addr);
    let (token, buffer) = (s.dir.join("token"), s.dir.join("buffer"));
    let args = [
        "--token-file",
        token.to_str().unwrap(),
        "--server",
        &server,
        "--map",
        s.map.to_str().unwrap(),
        "--buffer",
        buffer.to_str().unwrap(),
        "--timeout-ms",
        "200",
        "--batch-ms",
        "50",
        "--name",
        "modbus-health",
        "--health-ms",
        "200",
    ];
    let (_connector, line) = start(&binaries().0, &args);
    assert_eq!(line, "polling 16 tags on 1 devices");
    // The server's token is an admin's, so the connector defines its health tags itself.
    let h = |tag: &str| format!("_vajradb/connector/modbus-health/{tag}");
    let connected = h("device/plc/connected");
    s.until(&connected, t0, |p| p.1 == 1.0 && p.2 == GOOD);
    let received = s.until(&h("readings/received"), t0, |p| p.1 >= 16.0);
    s.until(&h("readings/sent"), t0, |p| p.1 >= 16.0);
    s.until(&h("last_send_time"), t0, |p| p.1 * 1000.0 >= t0 as f64);
    s.until(&h("buffer/readings"), t0, |_| true);
    s.until(&h("buffer/bytes"), t0, |_| true);
    s.until(&h("buffer/oldest_age_seconds"), t0, |p| p.1 < 60.0);
    s.until(&h("readings/dropped"), t0, |p| p.1 == 0.0);
    s.until(&h("readings/unreadable"), t0, |_| true);
    s.until(&h("process/cpu_seconds"), t0, |_| true);
    s.until(&h("process/resident_memory_bytes"), t0, |p| p.1 > 1e6);
    // Polled every 100 ms: the count of readings received goes on growing.
    let first = received.last().unwrap().1;
    s.until(&h("readings/received"), t0, |p| p.1 >= first + 32.0);

    // The device stops: not connected, with its Bad code; back, connected again.
    drop(tcp);
    let down = s.until(&connected, t0, |p| p.1 == 0.0 && p.2 == BAD_NO_ANSWER);
    let down_at = down.last().unwrap().0;
    let _tcp = TcpDevice::start(port, Device::new());
    s.until(&connected, down_at + 1, |p| p.1 == 1.0 && p.2 == GOOD);
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[test]
fn health_refused_by_a_limited_token_does_not_hold_up_readings() {
    let (s, _server) = Setup::new("limited");
    let tcp = TcpDevice::start(0, Device::new());
    s.write_map(&format!("tcp:127.0.0.1:{}", tcp.port), MAP);
    // A health tag defined by an admin, which the connector's token, limited to `m/`, may not
    // write: the server refuses every batch holding it.
    let health = "_vajradb/connector/modbus-limited/readings/received";
    let settings = json!({"tag": health, "codec": "lossless"}).to_string();
    assert_eq!(
        http_as(Some(TOKEN), &s.addr, "PUT", "/tags", &settings).0,
        204
    );
    let server = format!("http://{}", s.addr);
    let (token, buffer) = (s.dir.join("limited"), s.dir.join("buffer"));
    let args = [
        "--token-file",
        token.to_str().unwrap(),
        "--server",
        &server,
        "--map",
        s.map.to_str().unwrap(),
        "--buffer",
        buffer.to_str().unwrap(),
        "--timeout-ms",
        "200",
        "--batch-ms",
        "50",
        "--name",
        "modbus-limited",
        "--health-ms",
        "100",
    ];
    let (connector, line) = start(&binaries().0, &args);
    assert_eq!(line, "polling 16 tags on 1 devices");
    connector.logs("sending health readings forbidden");
    // Readings go on arriving while health is refused, health after health.
    for _ in 0..3 {
        let t0 = now_ms();
        s.until("m/u16", t0, |p| p.0 >= t0 && p.1 == 60000.0);
    }
    assert_eq!(recorded(&s.addr, health, now_ms() - 60_000), vec![]);
    drop(connector);
    let _ = std::fs::remove_dir_all(&s.dir);
}
