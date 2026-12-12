//! Runs an OPC UA server in-process (async-opcua's, with a node manager that refuses nodes it
//! does not have), a `vajradb-server` and the connector,
//! changes values (Good, Uncertain, Bad, and some that are not numbers) and checks the server
//! stored them under the right tags with their quality, then restarts the OPC UA server and
//! checks the connector subscribes again and its health tags say so. Also checks that a node
//! refused at first is taken once the running server gains it, that a stopped connector
//! exits 0 and keeps what it took, and that the connector and browse work through a
//! SignAndEncrypt session with a login, trusting certificates only explicitly.
//!
//! The server binary must be built: `cargo test` at the workspace root builds it; alone, run
//! `cargo build -p vajradb-server` first.
#![cfg(unix)]

#[path = "../../../tests/first_lines.rs"]
mod first_lines;
use first_lines::{drain_stderr, first_lines};

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use opcua::server::address_space::AddressSpace;
use opcua::server::node_manager::memory::{
    InMemoryNodeManager, InMemoryNodeManagerBuilder, InMemoryNodeManagerImpl,
    InMemoryNodeManagerImplBuilder, SimpleNodeManagerBuilder,
};
use opcua::server::node_manager::{MonitoredItemRef, RequestContext, ServerContext};
use opcua::server::{
    CreateMonitoredItem, ServerBuilder, ServerEndpoint, ServerHandle, ServerUserToken,
    diagnostics::NamespaceMetadata,
};
use opcua::sync::RwLock;
use opcua::types::{DataValue, DateTime, NodeId, StatusCode, TimestampsToReturn, Variant};
use serde_json::{Value, json};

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
/// an OPC UA server just closed can be listened on again at once. A port in use is tried again for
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
const TOKEN: &str = "opcua-connector-test-token";

/// Sends an HTTP request with the test token and returns the status and the body.
fn http(addr: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    http_as(Some(TOKEN), addr, method, path, body)
}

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

/// The points stored for `tag` in the 10 minutes from `t0`, as (t, v, q); empty if the tag is
/// unknown.
fn recorded(addr: &str, tag: &str, t0: i64) -> Vec<(i64, f64, u32)> {
    let path = format!(
        "/recorded?tag={}&start={t0}&end={}",
        tag.replace('/', "%2F"),
        t0 + 600_000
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

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// The connector's and the server's binaries.
fn binaries() -> (PathBuf, PathBuf) {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_vajradb-opcua"));
    let server = bin.with_file_name("vajradb-server");
    assert!(
        server.exists(),
        "build the server first: cargo build -p vajradb-server"
    );
    (bin, server)
}

const NAMESPACE: &str = "urn:vajradb-test";
/// The variables of the test server, their first values, and their tags; `Unknown`'s tag is
/// not in the catalog.
const VARIABLES: [(&str, &str); 5] = [
    ("Temp", "plant/TI-101"),
    ("Running", "plant/running"),
    ("Count", "plant/count"),
    ("Name", "plant/name"),
    ("Unknown", "plant/unknown"),
];
const GOOD: u32 = 0;
/// The user the secure test server takes, and its password.
const USER: &str = "operator";
const PASSWORD: &str = "s3cret";

/// The test server's node manager: async-opcua's in-memory one, except that it refuses a
/// monitored item for a node it does not have (BadNodeIdUnknown), as real servers do (the
/// stock managers take it and report its value Bad), and counts the monitored items it holds
/// for each node.
struct Refusing {
    namespaces: Vec<NamespaceMetadata>,
    items: Mutex<HashMap<NodeId, usize>>,
}

#[async_trait::async_trait]
impl InMemoryNodeManagerImpl for Refusing {
    async fn init(&self, _: &mut AddressSpace, _: ServerContext) {}

    fn name(&self) -> &str {
        "test"
    }

    fn namespaces(&self) -> Vec<NamespaceMetadata> {
        self.namespaces.clone()
    }

    async fn create_value_monitored_items(
        &self,
        context: &RequestContext,
        address_space: &RwLock<AddressSpace>,
        items: &mut [&mut &mut CreateMonitoredItem],
    ) {
        let space = address_space.read();
        let mut held = self.items.lock().unwrap();
        for item in items.iter_mut() {
            let node = item.item_to_monitor().node_id.clone();
            if !space.node_exists(&node) {
                item.set_status(StatusCode::BadNodeIdUnknown);
                continue;
            }
            let value = space.read(
                context,
                item.item_to_monitor(),
                0.0,
                TimestampsToReturn::Both,
            );
            item.set_initial_value(value);
            item.set_status(StatusCode::Good);
            *held.entry(node).or_default() += 1;
        }
    }

    async fn delete_monitored_items(&self, _: &RequestContext, items: &[&MonitoredItemRef]) {
        let mut held = self.items.lock().unwrap();
        for item in items {
            *held.entry(item.node_id().clone()).or_default() -= 1;
        }
    }
}

type Nodes = InMemoryNodeManager<Refusing>;

/// An OPC UA server, anonymous with security None, on `127.0.0.1:port` (any free port for 0),
/// with the [`VARIABLES`] in namespace [`NAMESPACE`], managed by [`Refusing`]; stopped when
/// dropped.
struct UaServer {
    port: u16,
    handle: ServerHandle,
    nodes: Arc<Nodes>,
    ns: u16,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl UaServer {
    fn start(port: u16, pki: &Path) -> UaServer {
        UaServer::start_with(port, pki, false)
    }

    /// With `secure`, its only endpoint is SignAndEncrypt with Basic256Sha256, taking
    /// [`USER`] with [`PASSWORD`], or the user certificate [`user_cert`] makes in `pki`, and no
    /// anonymous login; its own certificate is made in `pki` if absent, and it trusts the
    /// clients' certificates in `pki/trusted`.
    fn start_with(port: u16, pki: &Path, secure: bool) -> UaServer {
        // Listening before the thread starts, so connections wait in the backlog meanwhile.
        let listener = listen(port);
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        let pki = pki.to_path_buf();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let namespace = NamespaceMetadata {
                    namespace_uri: NAMESPACE.into(),
                    ..Default::default()
                };
                // The simple manager's builder registers the namespace.
                let refusing = |context, space: &mut AddressSpace| Refusing {
                    namespaces: SimpleNodeManagerBuilder::new(namespace, "test")
                        .build(context, space)
                        .namespaces(),
                    items: Mutex::default(),
                };
                let builder = if secure {
                    let users = [USER.to_string(), "badge".to_string()];
                    let endpoint = ServerEndpoint::new_basic256sha256_sign_encrypt("/", &users);
                    let (badge, _) = user_cert(&pki);
                    ServerBuilder::new()
                        .application_name("vajradb test server")
                        .add_endpoint("secure", endpoint)
                        .add_user_token(USER, ServerUserToken::user_pass(USER, PASSWORD))
                        .add_user_token("badge", ServerUserToken::x509("badge", &badge))
                        .discovery_urls(vec!["/".into()])
                } else {
                    ServerBuilder::new_anonymous("vajradb test server")
                };
                let (server, handle) = builder
                    .application_uri("urn:vajradb-test-server")
                    .host("127.0.0.1")
                    .port(port)
                    .pki_dir(pki)
                    .create_sample_keypair(secure)
                    .with_node_manager(InMemoryNodeManagerBuilder::new(refusing))
                    .build()
                    .unwrap();
                let nodes = handle.node_managers().get_by_name::<Nodes>("test").unwrap();
                let ns = handle.get_namespace_index(NAMESPACE).unwrap();
                {
                    use opcua::nodes::Variable;
                    let mut space = nodes.address_space().write();
                    let folder = NodeId::new(ns, "Plant");
                    space.add_folder(&folder, "Plant", "Plant", &NodeId::objects_folder_id());
                    let first: [Variant; 5] = [
                        0.0f64.into(),
                        false.into(),
                        0i32.into(),
                        "boiler".into(),
                        0.0f64.into(),
                    ];
                    use opcua::nodes::{NodeBase, VariableBuilder};
                    use opcua::types::{DataTypeId, EUInformation, ExtensionObject};
                    let variables = VARIABLES
                        .iter()
                        .zip(first)
                        .map(|((name, _), v)| {
                            let mut v = Variable::new(&NodeId::new(ns, *name), *name, *name, v);
                            if *name == "Temp" {
                                v.set_description("Boiler\ttemperature".into());
                            }
                            v
                        })
                        .collect();
                    space.add_variables(variables, &folder);
                    // `Temp` has an engineering unit and `Count` only a unit, as browse finds
                    // them.
                    for (name, unit) in [("Temp", "°C"), ("Count", "pcs")] {
                        let eu = EUInformation {
                            display_name: unit.into(),
                            ..Default::default()
                        };
                        VariableBuilder::new(
                            &NodeId::new(ns, format!("{name}.EngineeringUnits")),
                            "EngineeringUnits",
                            "EngineeringUnits",
                        )
                        .data_type(DataTypeId::EUInformation)
                        .value(ExtensionObject::from_message(eu))
                        .property_of(NodeId::new(ns, name))
                        .insert(&mut *space);
                    }
                }
                tx.send((handle.clone(), nodes, ns)).unwrap();
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                server.run_with(listener).await.unwrap();
            });
        });
        let (handle, nodes, ns) = rx.recv().unwrap();
        UaServer {
            port,
            handle,
            nodes,
            ns,
            thread: Some(thread),
        }
    }

    /// Adds a variable `name` (a Double, 0) to folder `Plant` while the server runs.
    fn add(&self, name: &str) {
        let variable = opcua::nodes::Variable::new(&NodeId::new(self.ns, name), name, name, 0.0f64);
        let mut space = self.nodes.address_space().write();
        space.add_variables(vec![variable], &NodeId::new(self.ns, "Plant"));
    }

    /// Adds object `name` of type `kind` to folder `Plant` while the server runs, with variables
    /// `Speed` (a Double) and `Mode` (an Int32). `MotorType` is made the first time, and `kind`,
    /// if another, as a subtype of it.
    fn add_motor(&self, name: &str, kind: &str) {
        use opcua::nodes::{ObjectBuilder, ObjectTypeBuilder, VariableBuilder};
        use opcua::types::{DataTypeId, ObjectTypeId};
        let ns = self.ns;
        let base = NodeId::new(ns, "MotorType");
        let motor_type = NodeId::new(ns, kind);
        let mut space = self.nodes.address_space().write();
        for (t, parent) in [
            (&base, NodeId::from(ObjectTypeId::BaseObjectType)),
            (&motor_type, base.clone()),
        ] {
            if !space.node_exists(t) {
                let name = t.identifier.to_string();
                ObjectTypeBuilder::new(t, name.as_str(), name.as_str())
                    .subtype_of(parent)
                    .insert(&mut *space);
            }
        }
        let motor = NodeId::new(ns, name);
        ObjectBuilder::new(&motor, name, name)
            .organized_by(NodeId::new(ns, "Plant"))
            .has_type_definition(motor_type)
            .insert(&mut *space);
        for (var, dt, v) in [
            ("Speed", DataTypeId::Double, Variant::from(0.0f64)),
            ("Mode", DataTypeId::Int32, Variant::from(0i32)),
        ] {
            VariableBuilder::new(&NodeId::new(ns, format!("{name}.{var}")), var, var)
                .data_type(dt)
                .value(v)
                .component_of(motor.clone())
                .insert(&mut *space);
        }
    }

    /// How many monitored items the server holds for each node it has taken one for.
    fn items(&self) -> HashMap<String, usize> {
        let held = self.nodes.inner().items.lock().unwrap();
        held.iter().map(|(n, &k)| (n.to_string(), k)).collect()
    }

    /// Sets variable `name` to `value` with `status`, at `t` (milliseconds since the epoch) as
    /// its source time.
    fn set(&self, name: &str, value: Option<Variant>, status: StatusCode, t: i64) {
        // DateTime counts 100 ns ticks since 1601.
        let ticks = t * 10_000 + 116_444_736_000_000_000;
        let dv = DataValue {
            value,
            status: Some(status),
            source_timestamp: Some(DateTime::from(ticks)),
            server_timestamp: Some(DateTime::now()),
            ..Default::default()
        };
        let id = NodeId::new(self.ns, name);
        self.nodes
            .set_value(self.handle.subscriptions(), &id, None, dv)
            .unwrap();
        // More than a publishing interval, so the server's queue of one change never overflows.
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// A user certificate and its key in `pki/user`, made if absent, for X.509 login.
fn user_cert(pki: &Path) -> (PathBuf, PathBuf) {
    use opcua::crypto::{CertificateStore, X509Data};
    let (cert, key) = (pki.join("user/cert.der"), pki.join("user/key.pem"));
    if !cert.exists() {
        let data = X509Data {
            key_size: 2048,
            common_name: "badge".into(),
            organization: "test".into(),
            organizational_unit: "test".into(),
            country: "IE".into(),
            state: "Dublin".into(),
            alt_host_names: X509Data::alt_host_names("urn:badge", None, false, false, false),
            certificate_duration_days: 30,
        };
        CertificateStore::create_certificate_and_key(&data, false, &cert, &key).unwrap();
    }
    (cert, key)
}

impl Drop for UaServer {
    fn drop(&mut self) {
        self.handle.cancel();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// An OPC UA server, a `vajradb-server` with lossless tags for every variable but `Unknown`,
/// and a node list mapping each variable to its tag, in fresh directories named after `name`.
struct Setup {
    ua_port: u16,
    addr: String,
    dir: PathBuf,
    buffer: PathBuf,
    nodes: PathBuf,
    pki: PathBuf,
}

impl Setup {
    /// With `unit`, the server's data directory is in that unit.
    fn new(name: &str, unit: Option<&str>) -> (Setup, UaServer, Process) {
        Setup::with(name, unit, false)
    }

    /// With `secure`, the OPC UA server is [`UaServer::start_with`]'s secure one.
    fn with(name: &str, unit: Option<&str>, secure: bool) -> (Setup, UaServer, Process) {
        let dir = std::env::temp_dir().join(format!("vajradb-opcua-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pki = dir.join("ua-pki");
        let ua = UaServer::start_with(0, &pki, secure);
        let mut s = Setup {
            ua_port: ua.port,
            addr: String::new(),
            buffer: dir.join("buffer"),
            nodes: dir.join("nodes.tsv"),
            pki,
            dir,
        };
        let mut list = "# node id\ttag\n".to_string();
        for (name, tag) in VARIABLES {
            list += &format!("ns={};s={name}\t{tag}\n", ua.ns);
        }
        std::fs::write(&s.nodes, list).unwrap();
        // The server requires a token, so every test shows the connector sends its own.
        let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, TOKEN.as_bytes());
        let hex: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        let tokens = s.dir.join("tokens");
        std::fs::write(&tokens, format!("{hex} admin test\n")).unwrap();
        std::fs::write(s.dir.join("token"), TOKEN).unwrap();
        let data = s.dir.join("data");
        let mut args = vec![
            "--dir",
            data.to_str().unwrap(),
            "--listen",
            "127.0.0.1:0",
            "--tokens",
            tokens.to_str().unwrap(),
        ];
        if let Some(unit) = unit {
            args.extend(["--unit", unit]);
        }
        // The server takes a free port itself and says which: no other program can take it
        // between a test choosing it and the server listening.
        let (server, line) = start(&binaries().1, &args);
        s.addr = line.strip_prefix("listening on ").unwrap().to_string();
        assert_eq!(http_as(None, &s.addr, "GET", "/tags", "").0, 401);
        for (_, tag) in &VARIABLES[..4] {
            let settings = json!({"tag": tag, "codec": "lossless"}).to_string();
            assert_eq!(http(&s.addr, "PUT", "/tags", &settings).0, 204);
        }
        (s, ua, server)
    }

    /// Starts the connector and waits until it has subscribed to every node.
    fn connector(&self, batch_ms: &str) -> Process {
        self.connector_saying(batch_ms, "subscribed to 5 of 5 nodes", &[])
    }

    /// Starts the connector with `extra` options and waits until it prints `first`.
    fn connector_saying(&self, batch_ms: &str, first: &str, extra: &[&str]) -> Process {
        let endpoint = format!("opc.tcp://127.0.0.1:{}/", self.ua_port);
        let server = format!("http://{}", self.addr);
        let token = self.dir.join("token");
        let mut args = vec![
            "--token-file",
            token.to_str().unwrap(),
            "--endpoint",
            &endpoint,
            "--server",
            &server,
            "--nodes",
            self.nodes.to_str().unwrap(),
            "--buffer",
            self.buffer.to_str().unwrap(),
            "--sampling-ms",
            "50",
            "--publishing-ms",
            "100",
            "--batch-ms",
            batch_ms,
        ];
        args.extend(extra);
        let (p, line) = start(&binaries().0, &args);
        assert_eq!(line, first);
        p
    }

    /// Waits until `tag` has `n` points from `t0` on, at most 30 seconds, and returns them.
    fn expect(&self, tag: &str, t0: i64, n: usize) -> Vec<(i64, f64, u32)> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let got = recorded(&self.addr, tag, t0);
            if got.len() >= n || Instant::now() > deadline {
                return got;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Waits until `tag` has a point from `t0` on that `want` holds for, at most 30 seconds,
    /// and returns the points up to it.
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

#[test]
fn readings_are_stored_under_their_tags_with_their_quality() {
    let (s, ua, _server) = Setup::new("store", None);
    let start = now_ms();
    let health = ["--name", "opcua-health", "--health-ms", "200"];
    let _connector = s.connector_saying("100", "subscribed to 5 of 5 nodes", &health);
    // The server's token is an admin's, so the connector defines its health tags itself.
    let h = |tag: &str| format!("_vajradb/connector/opcua-health/{tag}");
    let connected = h("endpoint/connected");
    s.until(&connected, start, |p| p.1 == 1.0 && p.2 == GOOD);
    // After the variables' first values, so these are the only points in the 10 minutes from
    // T0; a second apart and increasing, as the test server samples by source time.
    let t0 = now_ms() + 60_000;
    let t = |i: i64| t0 + i * 1000;
    let uncertain = StatusCode::UncertainSensorNotAccurate;
    let bad = StatusCode::BadSensorFailure;
    ua.set("Temp", Some(21.5.into()), StatusCode::Good, t(1));
    ua.set("Temp", Some(22.0.into()), uncertain, t(2));
    // A Bad value without a value (an empty variant), then one with a meaningless value: both
    // are stored without one.
    ua.set("Temp", Some(Variant::Empty), bad, t(3));
    ua.set(
        "Temp",
        Some(99.0.into()),
        StatusCode::BadCommunicationError,
        t(4),
    );
    ua.set("Temp", Some(23.0.into()), StatusCode::Good, t(5));
    ua.set("Running", Some(true.into()), StatusCode::Good, t(1));
    ua.set("Count", Some(7i32.into()), StatusCode::Good, t(1));
    ua.set("Name", Some("turbine".into()), StatusCode::Good, t(1));
    ua.set("Unknown", Some(1.0.into()), StatusCode::Good, t(1));

    let temp = s.expect("plant/TI-101", t0, 5);
    assert_eq!(
        temp,
        [
            (t(1), 21.5, GOOD),
            (t(2), 22.0, uncertain.bits()),
            (t(3), 0.0, bad.bits()),
            (t(4), 0.0, StatusCode::BadCommunicationError.bits()),
            (t(5), 23.0, GOOD),
        ]
    );
    assert_eq!(s.expect("plant/running", t0, 1), [(t(1), 1.0, GOOD)]);
    assert_eq!(s.expect("plant/count", t0, 1), [(t(1), 7.0, GOOD)]);
    // Strings are skipped; the first values, at the start, were stored.
    let now = now_ms();
    assert_eq!(recorded(&s.addr, "plant/name", now - 600_000), []);
    assert_eq!(recorded(&s.addr, "plant/running", now - 600_000)[0].1, 0.0);
    // The tag not in the catalog was skipped, not created.
    let (status, _) = http(&s.addr, "GET", "/snapshot?tag=plant%2Funknown", "");
    assert_eq!(status, 404);
    // The health tags count the numbers received (the first values and the changes above), those
    // sent, the strings unreadable and the tag not in the catalog skipped.
    let received = s.until(&h("readings/received"), start, |p| p.1 >= 12.0);
    let received = received.last().unwrap().1;
    s.until(&h("readings/sent"), start, |p| p.1 >= 11.0);
    s.until(&h("readings/unreadable"), start, |p| p.1 >= 2.0);
    s.until(&h("readings/skipped"), start, |p| p.1 >= 1.0);

    // The OPC UA server goes away and comes back (a new server, on the same port): the
    // connector says it is not connected, with a Bad code, then reconnects and subscribes
    // again.
    drop(ua);
    let bad = |q: u32| StatusCode::from(q).is_bad();
    let down = s.until(&connected, start, |p| p.1 == 0.0 && bad(p.2));
    let down_at = down.last().unwrap().0;
    let ua = UaServer::start(s.ua_port, &s.pki);
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut i = 10;
    let got = loop {
        // Until the connector is back, these changes go nowhere; set new ones until one lands.
        ua.set("Temp", Some(30.0.into()), StatusCode::Good, t(i));
        std::thread::sleep(Duration::from_millis(500));
        let got = recorded(&s.addr, "plant/TI-101", t(10));
        if !got.is_empty() || Instant::now() > deadline {
            break got;
        }
        ua.set("Temp", Some(31.0.into()), StatusCode::Good, t(i + 1));
        i += 2;
    };
    assert!(
        !got.is_empty(),
        "nothing stored after the OPC UA server came back"
    );
    assert!(
        got.iter()
            .all(|&(_, v, q)| q == GOOD && (v == 30.0 || v == 31.0)),
        "{got:?}"
    );
    s.until(&connected, down_at + 1, |p| p.1 == 1.0 && p.2 == GOOD);
    s.until(&h("readings/received"), down_at, |p| p.1 > received);

    drop(_connector);
    drop(_server);
    let _ = std::fs::remove_dir_all(&s.dir);
}

/// Sets `name` to 1.0, 2.0, ... a second apart from `t0` until `tag` has a point from `t0` on
/// (at most 60 seconds), and returns its points.
fn set_until_stored(
    s: &Setup,
    ua: &UaServer,
    name: &str,
    tag: &str,
    t0: i64,
) -> Vec<(i64, f64, u32)> {
    let deadline = Instant::now() + Duration::from_secs(60);
    for i in 1.. {
        ua.set(
            name,
            Some((i as f64).into()),
            StatusCode::Good,
            t0 + i * 1000,
        );
        std::thread::sleep(Duration::from_millis(250));
        let got = recorded(&s.addr, tag, t0);
        if !got.is_empty() || Instant::now() > deadline {
            return got;
        }
    }
    unreachable!()
}

#[test]
fn refused_nodes_are_asked_for_again() {
    let (s, ua, _server) = Setup::new("refused", None);
    let settings = json!({"tag": "plant/later", "codec": "lossless"}).to_string();
    assert_eq!(http(&s.addr, "PUT", "/tags", &settings).0, 204);
    // A node this OPC UA server does not have yet: refused.
    let later = format!("ns={};s=Later", ua.ns);
    let list = std::fs::read_to_string(&s.nodes).unwrap() + &format!("{later}\tplant/later\n");
    std::fs::write(&s.nodes, list).unwrap();
    let _connector = s.connector_saying("100", "subscribed to 5 of 6 nodes", &[]);
    assert_eq!(ua.items().get(&later), None);

    // The server gains the node while both run (a new PLC program, say): the connector asks
    // again and the server takes it now.
    ua.add("Later");
    let t0 = now_ms() + 60_000;
    let got = set_until_stored(&s, &ua, "Later", "plant/later", t0);
    assert!(
        !got.is_empty(),
        "nothing stored for the node refused at first"
    );
    assert!(
        got.iter()
            .all(|&(t, v, q)| t == t0 + v as i64 * 1000 && q == GOOD),
        "{got:?}"
    );
    // One monitored item for each node, the one refused at first included.
    let items = ua.items();
    assert_eq!(items.len(), 6, "{items:?}");
    assert!(items.values().all(|&k| k == 1), "{items:?}");
    drop(_connector);
    drop(_server);
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[test]
fn a_reconnect_asks_for_refused_nodes_at_once() {
    let (s, ua, _server) = Setup::new("backoff", None);
    let settings = json!({"tag": "plant/later", "codec": "lossless"}).to_string();
    assert_eq!(http(&s.addr, "PUT", "/tags", &settings).0, 204);
    let list = std::fs::read_to_string(&s.nodes).unwrap()
        + &format!("ns={};s=Later\tplant/later\n", ua.ns);
    std::fs::write(&s.nodes, list).unwrap();
    let _connector = s.connector_saying("100", "subscribed to 5 of 6 nodes", &[]);
    // Refused at once and after 5 seconds: the next try is 10 seconds later, 15 from the start.
    std::thread::sleep(Duration::from_secs(6));

    // The OPC UA server is replaced by one that has the node: the connector reconnects and
    // asks at once, rather than when the wait it had reached runs out.
    drop(ua);
    let ua = UaServer::start(s.ua_port, &s.pki);
    ua.add("Later");
    let back = Instant::now();
    let t0 = now_ms() + 60_000;
    let got = set_until_stored(&s, &ua, "Later", "plant/later", t0);
    assert!(!got.is_empty(), "nothing stored for the refused node");
    let took = back.elapsed();
    assert!(
        took < Duration::from_secs(5),
        "taken {took:?} after the restart"
    );
    drop(_connector);
    drop(_server);
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[test]
fn a_reconnect_while_a_sync_is_due_leaves_one_item_per_node() {
    let (s, ua, _server) = Setup::new("due", None);
    let later = format!("ns={};s=Later", ua.ns);
    let list = std::fs::read_to_string(&s.nodes).unwrap() + &format!("{later}\tplant/later\n");
    std::fs::write(&s.nodes, list).unwrap();
    let _connector = s.connector_saying("100", "subscribed to 5 of 6 nodes", &[]);

    // The OPC UA server goes away for longer than the 5 seconds to the next sync, so that sync
    // is due when the connection comes back, as the client stack recreates the subscription on
    // the new server, which has the refused node now.
    drop(ua);
    std::thread::sleep(Duration::from_secs(6));
    let ua = UaServer::start(s.ua_port, &s.pki);
    ua.add("Later");
    let deadline = Instant::now() + Duration::from_secs(20);
    while ua.items().len() < 6 {
        assert!(Instant::now() < deadline, "{:?}", ua.items());
        std::thread::sleep(Duration::from_millis(100));
    }
    // Past the next sync too: still one monitored item per node.
    std::thread::sleep(Duration::from_secs(6));
    let items = ua.items();
    assert_eq!(items.len(), 6, "{items:?}");
    assert!(items.values().all(|&k| k == 1), "{items:?}");
    assert_eq!(items[&later], 1);
    drop(_connector);
    drop(_server);
    let _ = std::fs::remove_dir_all(&s.dir);
}

/// Sends `signal` (`HUP`, `TERM`) to `p`.
#[test]
fn an_encrypted_session_with_a_login() {
    let (s, ua, _server) = Setup::with("secure", None, true);
    let endpoint = format!("opc.tcp://127.0.0.1:{}/", s.ua_port);
    let pki = s.dir.join("pki");
    let password = s.dir.join("password");
    std::fs::write(&password, format!("{PASSWORD}\n")).unwrap();
    let wrong = s.dir.join("wrong");
    std::fs::write(&wrong, "guess\n").unwrap();
    let secure = |password: &Path| {
        let p = password.to_str().unwrap().to_string();
        let pki = pki.to_str().unwrap().to_string();
        [
            "--security-mode".into(),
            "SignAndEncrypt".into(),
            "--pki".into(),
            pki,
            "--user".into(),
            USER.into(),
            "--password-file".into(),
            p,
        ]
    };
    // Runs the connector until it exits, and returns what it wrote to stderr.
    let failing = |extra: &[String]| {
        let out = Command::new(binaries().0)
            .args([
                "--endpoint",
                &endpoint,
                "--nodes",
                s.nodes.to_str().unwrap(),
            ])
            .args(["--buffer", s.buffer.to_str().unwrap()])
            .args(extra)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    };

    // Not a policy the server offers: the error names those it does.
    let mut args = secure(&password).to_vec();
    args.extend(["--security-policy".into(), "Aes256_Sha256_RsaPss".into()]);
    let err = failing(&args);
    assert!(
        err.contains(
            "no endpoint with security mode SignAndEncrypt and policy Aes256_Sha256_RsaPss"
        ) && err.contains("it offers: SignAndEncrypt Basic256Sha256 (UserName, Certificate)"),
        "{err}"
    );
    // The server's certificate is not trusted yet: the connector stops, saying where it put
    // it and where to move it.
    let err = failing(&secure(&password));
    assert!(err.contains("its certificate is not trusted"), "{err}");
    assert!(err.contains("to trust it"), "{err}");
    let rejected = std::fs::read_dir(pki.join("rejected")).unwrap();
    let rejected: Vec<_> = rejected.map(|e| e.unwrap().path()).collect();
    assert_eq!(rejected.len(), 1, "{rejected:?}");
    let name = rejected[0].file_name().unwrap();
    std::fs::rename(&rejected[0], pki.join("trusted").join(name)).unwrap();
    // The OPC UA server does not trust the connector's certificate yet: it refuses the session,
    // and the connector stops, naming its certificate.
    let err = failing(&secure(&password));
    assert!(
        err.contains("session refused (BadCertificateUntrusted)"),
        "{err}"
    );
    assert!(
        err.contains("own/cert.der, trust it on the server"),
        "{err}"
    );
    let rejected = std::fs::read_dir(s.pki.join("rejected")).unwrap();
    let rejected: Vec<_> = rejected.map(|e| e.unwrap().path()).collect();
    assert_eq!(rejected.len(), 1, "{rejected:?}");
    let name = rejected[0].file_name().unwrap();
    std::fs::rename(&rejected[0], s.pki.join("trusted").join(name)).unwrap();
    // Trusted now, but a wrong password: refused, and the connector stops.
    let err = failing(&secure(&wrong));
    assert!(err.contains("login refused"), "{err}");

    // The right password: the values come through the encrypted session.
    let args = secure(&password);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let connector = s.connector_saying("100", "subscribed to 5 of 5 nodes", &args);
    let t0 = now_ms() + 60_000;
    let got = set_until_stored(&s, &ua, "Temp", "plant/TI-101", t0);
    assert!(
        !got.is_empty(),
        "nothing stored through the encrypted session"
    );

    // The OPC UA server restarts (the same certificate): the connector reconnects, encrypted.
    drop(ua);
    let ua = UaServer::start_with(s.ua_port, &s.pki, true);
    let t1 = now_ms() + 120_000;
    let got = set_until_stored(&s, &ua, "Temp", "plant/TI-101", t1);
    assert!(
        !got.is_empty(),
        "nothing stored after the OPC UA server came back"
    );

    // Browse connects the same way, logging in with a password or a certificate.
    let browse = |login: &[&str]| {
        let out = Command::new(binaries().0)
            .args([
                "browse",
                "--endpoint",
                &endpoint,
                "--security-mode",
                "SignAndEncrypt",
            ])
            .args(["--pki", pki.to_str().unwrap()])
            .args(login)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let out = String::from_utf8(out.stdout).unwrap();
        assert!(
            out.contains(&format!("ns={};s=Temp\tPlant/Temp\n", ua.ns)),
            "{out}"
        );
    };
    browse(&[
        "--user",
        USER,
        "--password-file",
        password.to_str().unwrap(),
    ]);
    let (cert, key) = user_cert(&s.pki);
    browse(&[
        "--user-cert",
        cert.to_str().unwrap(),
        "--user-key",
        key.to_str().unwrap(),
    ]);

    drop(connector);
    drop(ua);
    let _ = std::fs::remove_dir_all(&s.dir);
}

fn signal(p: &Process, signal: &str) {
    let pid = p.0.id().to_string();
    let sent = Command::new("kill")
        .args([&format!("-{signal}"), &pid])
        .status();
    assert!(sent.unwrap().success());
}

#[test]
fn sighup_rereads_the_node_list() {
    let (s, ua, _server) = Setup::new("reload", None);
    let list = |names: &[&str]| {
        let lines = VARIABLES.iter().filter(|(n, _)| names.contains(n));
        let lines = lines.map(|(n, tag)| format!("ns={};s={n}\t{tag}\n", ua.ns));
        std::fs::write(&s.nodes, lines.collect::<String>()).unwrap();
    };
    list(&["Temp", "Count", "Name", "Unknown"]);
    let connector = s.connector_saying("100", "subscribed to 4 of 4 nodes", &[]);
    let t0 = now_ms() + 60_000;
    let t = |i: i64| t0 + i * 1000;
    ua.set("Temp", Some(1.0.into()), StatusCode::Good, t(1));
    ua.set("Count", Some(1i32.into()), StatusCode::Good, t(1));
    ua.set("Running", Some(true.into()), StatusCode::Good, t(1));
    assert_eq!(s.expect("plant/count", t0, 1), [(t(1), 1.0, GOOD)]);

    // A bad list is refused, and the old one kept.
    std::fs::write(&s.nodes, "ns=2;s=Temp plant/TI-101\n").unwrap();
    signal(&connector, "HUP");
    connector.logs("keeping the node list as it was");
    ua.set("Count", Some(2i32.into()), StatusCode::Good, t(2));
    assert_eq!(s.expect("plant/count", t0, 2).len(), 2);

    // Running added, Count removed, Temp kept: its values before, during and after the reload
    // all arrive.
    ua.set("Temp", Some(2.0.into()), StatusCode::Good, t(2));
    list(&["Temp", "Running", "Name", "Unknown"]);
    signal(&connector, "HUP");
    ua.set("Temp", Some(3.0.into()), StatusCode::Good, t(3));
    let got = set_until_stored(&s, &ua, "Running", "plant/running", t(100));
    assert!(!got.is_empty(), "nothing stored for the node added");
    ua.set("Temp", Some(4.0.into()), StatusCode::Good, t(4));
    ua.set("Count", Some(3i32.into()), StatusCode::Good, t(3));
    let temp: Vec<f64> = s
        .expect("plant/TI-101", t0, 4)
        .iter()
        .map(|p| p.1)
        .collect();
    assert_eq!(temp, [1.0, 2.0, 3.0, 4.0]);
    std::thread::sleep(Duration::from_secs(1));
    let count = recorded(&s.addr, "plant/count", t0);
    assert_eq!(
        count,
        [(t(1), 1.0, GOOD), (t(2), 2.0, GOOD)],
        "removed, yet stored"
    );
    // Added, Running sent its current value first, set before it was listed.
    assert_eq!(recorded(&s.addr, "plant/running", t0)[0], (t(1), 1.0, GOOD));
    drop(connector);
    drop(_server);
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[test]
fn browse_lists_numeric_variables_as_a_node_list() {
    let dir = std::env::temp_dir().join(format!("vajradb-opcua-browse-{}", std::process::id()));
    let ua = UaServer::start(0, &dir.join("pki"));
    let endpoint = format!("opc.tcp://127.0.0.1:{}/", ua.port);
    let browse = |args: &[&str]| {
        let out = Command::new(binaries().0)
            .args(["browse", "--endpoint", &endpoint])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let err = String::from_utf8(out.stderr).unwrap();
        (String::from_utf8(out.stdout).unwrap(), err)
    };
    let ns = ua.ns;
    // `Name` is a string: left out. The server's own diagnostics are not browsed.
    let (out, err) = browse(&[]);
    assert_eq!(
        out,
        format!(
            "# node id\ttag: the variables below i=85 on {endpoint}\n\
             ns={ns};s=Count\tPlant/Count\n\
             ns={ns};s=Running\tPlant/Running\n\
             ns={ns};s=Temp\tPlant/Temp\n\
             ns={ns};s=Unknown\tPlant/Unknown\n"
        )
    );
    assert!(!err.contains("stopped"), "{err}");
    // It is a node list the connector reads.
    assert_eq!(vajradb_opcua::nodes(&out).unwrap().len(), 4);
    // With --metadata, descriptions and units go to a file, under the same tags.
    let file = dir.join("metadata.tsv");
    let (with, _) = browse(&["--metadata", file.to_str().unwrap()]);
    assert_eq!(with, out);
    let text = std::fs::read_to_string(&file).unwrap();
    let lines: Vec<_> = text.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(
        lines,
        ["Plant/Count\t\tpcs", "Plant/Temp\tBoiler temperature\t°C"]
    );

    let root = format!("ns={ns};s=Plant");
    let (out, _) = browse(&["--root", &root]);
    assert!(
        out.ends_with(&format!("ns={ns};s=Unknown\tUnknown\n")),
        "{out}"
    );
    // Limits stop it early, and say so.
    let (out, err) = browse(&["--depth", "1"]);
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(err.contains("stopped"), "{err}");
    let (out, err) = browse(&["--root", &root, "--max-nodes", "3"]);
    assert!(out.lines().count() <= 3, "{out}");
    assert!(err.contains("stopped"), "{err}");
    drop(ua);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn browse_rules_choose_and_name_tags_and_list_new_nodes() {
    let dir = std::env::temp_dir().join(format!("vajradb-opcua-rules-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ua = UaServer::start(0, &dir.join("pki"));
    ua.add_motor("Motor1", "MotorType");
    let endpoint = format!("opc.tcp://127.0.0.1:{}/", ua.port);
    let browse = |args: &[&str]| {
        let out = Command::new(binaries().0)
            .args(["browse", "--endpoint", &endpoint])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let body = String::from_utf8(out.stdout).unwrap();
        body.lines()
            .filter(|l| !l.starts_with('#'))
            .map(String::from)
            .collect::<Vec<_>>()
    };
    let ns = ua.ns;
    // By name, by type definition (an object above the variable), by data type (Boolean), by
    // path; `Count` matches none, so is left out.
    let rules = dir.join("rules.tsv");
    std::fs::write(
        &rules,
        format!(
            "# discovery rules\n\
             exclude\tname=Unknown\n\
             include\ttype=ns={ns};s=MotorType\ttag=motors/{{-2}}/{{name}}\n\
             include\tdatatype=i=1\ttag=flags/{{name}}\n\
             include\tpath=Plant/*\tname=T*\ttag=temps/{{name}}\n"
        ),
    )
    .unwrap();
    let rules = rules.to_str().unwrap();
    let first = browse(&["--rules", rules]);
    assert_eq!(
        first,
        [
            format!("ns={ns};s=Running\tflags/Running"),
            format!("ns={ns};s=Motor1.Mode\tmotors/Motor1/Mode"),
            format!("ns={ns};s=Motor1.Speed\tmotors/Motor1/Speed"),
            format!("ns={ns};s=Temp\ttemps/Temp"),
        ]
    );
    // The node list in use, with a tag a new node would take.
    let nodes = dir.join("nodes.tsv");
    let other = "ns=9;s=Elsewhere\tmotors/Motor2/Speed";
    std::fs::write(&nodes, format!("{}\n{other}\n", first.join("\n"))).unwrap();
    let known = ["--rules", rules, "--known", nodes.to_str().unwrap()];
    assert!(browse(&known).is_empty());
    // Nodes the running server gains are listed for review, and only they; `Motor2` is of a
    // subtype of `MotorType`, so the `type=` rule takes it.
    ua.add_motor("Motor2", "PumpMotorType");
    ua.add("Tank");
    assert_eq!(
        browse(&known),
        [
            format!("ns={ns};s=Motor2.Mode\tmotors/Motor2/Mode"),
            format!("ns={ns};s=Motor2.Speed\tmotors/Motor2/Speed_2"),
            format!("ns={ns};s=Tank\ttemps/Tank"),
        ]
    );
    // A data type by name or by node id: the same variables, Doubles (Temp, Unknown, Tank and
    // the motors' Speed; Duration and other subtypes of Double would be too).
    let by = |datatype: &str| {
        let file = dir.join(format!("{datatype}.tsv"));
        std::fs::write(&file, format!("include\tdatatype={datatype}\n")).unwrap();
        browse(&["--rules", file.to_str().unwrap()])
    };
    let doubles = by("Double");
    assert_eq!(doubles.len(), 5, "{doubles:?}");
    assert_eq!(by("i=11"), doubles);
    // Number takes the Int32s and the Boolean is not one.
    let numbers = by("Number");
    assert!(numbers.len() > doubles.len(), "{numbers:?}");
    assert!(
        !numbers.iter().any(|l| l.ends_with("Running")),
        "{numbers:?}"
    );
    // A bad rule is refused with its line.
    for (bad, error) in [
        ("include\tcolour=red\n", "line 1: unknown key \"colour\""),
        (
            "#\ninclude\tdatatype=Dubble\n",
            "line 2: \"Dubble\" is not a node id or a standard data type's name",
        ),
    ] {
        std::fs::write(dir.join("bad.tsv"), bad).unwrap();
        let out = Command::new(binaries().0)
            .args(["browse", "--endpoint", &endpoint, "--rules"])
            .arg(dir.join("bad.tsv"))
            .output()
            .unwrap();
        assert!(!out.status.success());
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.contains(error), "{err}");
    }
    drop(ua);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The times of `tag`'s readings in the connector's buffer at `dir` not yet taken by the
/// server, read from a copy of its files, since the running connector holds the buffer's lock.
fn buffered(dir: &Path, tag: &str) -> Vec<i64> {
    let copy = dir.with_extension("copy");
    let _ = std::fs::remove_dir_all(&copy);
    std::fs::create_dir_all(&copy).unwrap();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap();
        if path.extension().is_some_and(|e| e == "seg") || name == "read" {
            std::fs::copy(&path, copy.join(name)).unwrap();
        }
    }
    // A record being appended as it was copied is cut off on open, as after a crash.
    let mut buffer = vajradb_connect::Buffer::open(&copy, u64::MAX).unwrap();
    let (readings, _) = buffer.peek(usize::MAX).unwrap();
    readings
        .into_iter()
        .filter(|r| r.tag == tag)
        .map(|r| r.t)
        .collect()
}

#[test]
fn a_stopped_connector_exits_0_and_loses_nothing() {
    // The server is in seconds: the connector reads its unit and converts.
    let (s, ua, _server) = Setup::new("stop", Some("s"));
    // Batches wait a minute: what the connector holds when stopped is in its buffer.
    let mut connector = s.connector("60000");
    let t0 = now_ms() + 60_000;
    let t = |i: i64| t0 + i * 1000;
    // From 1: the first value is 0, and setting the same value again is no change.
    for i in 1..=5 {
        ua.set(
            "Count",
            Some(Variant::Int32(i)),
            StatusCode::Good,
            t(i as i64),
        );
    }
    // OPC UA does not send a change again: stop only once the buffer holds all five.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let held = buffered(&s.buffer, "plant/count");
        if held.iter().filter(|&&t| t >= t0).count() == 5 {
            break;
        }
        assert!(Instant::now() < deadline, "buffered: {held:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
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
    let t0_s = t0.div_euclid(1000);
    assert_eq!(
        recorded(&s.addr, "plant/count", t0_s),
        [],
        "nothing sent before the stop"
    );
    // Restarted, it sends what its buffer kept, in seconds.
    let _connector = s.connector("50");
    let want: Vec<_> = (1..=5).map(|i| (t0_s + i, i as f64, GOOD)).collect();
    assert_eq!(s.expect("plant/count", t0_s, 5), want);
    drop(ua);
    let _ = std::fs::remove_dir_all(&s.dir);
}
