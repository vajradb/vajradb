//! `vajradb-opcua`: the OPC UA connector. It connects to an OPC UA server, subscribes to the
//! nodes in its node list (each mapped to a tag), and sends their values, with their status
//! codes as quality, to a `vajradb-server` in batches. Readings of tags not in the server's
//! catalog are skipped and reported, never created.
//!
//! Each data change goes to an on-disk buffer (`vajradb_connect::Buffer`), synced in groups; a
//! sender thread drains the buffer to the server. If the OPC UA server goes away the client
//! stack reconnects and transfers or recreates the subscription; nothing is stored meanwhile. On
//! SIGTERM or Ctrl-C it stops taking data changes, syncs, closes the session and exits 0; the
//! buffer keeps whatever the server has not taken yet for the next start.
//!
//! Usage: see `USAGE`, and the user guide (docs/user/opcua.md).

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use opcua::client::transport::TcpConnector;
use opcua::client::{
    ClientBuilder, DataChangeCallback, IdentityToken, Session, SessionEventLoop, SessionPollResult,
};
use opcua::types::{
    DataValue, EndpointDescription, MessageSecurityMode, MonitoredItemCreateRequest, NodeId,
    TimestampsToReturn, UserTokenPolicy,
};
use vajradb_connect::{Buffer, Error, Reading};

const USAGE: &str = "usage: vajradb-opcua --nodes FILE [--endpoint URL] [--server URL] \
[--sampling-ms MS] [--publishing-ms MS] [--buffer DIR] [--buffer-mb MB] [--batch-size N] \
[--batch-ms MS] [--server-ca FILE] [--token-file FILE]
  --nodes          node list: one `node id<TAB>tag` per line (required)
  --endpoint       OPC UA server to subscribe to (default: opc.tcp://127.0.0.1:4840/)
  --server         VajraDB server to send to, http:// or https:// (default: http://127.0.0.1:8650)
  --server-ca      PEM file of the CA certificates to trust for an https:// server (default:
                   the public CAs)
  --token-file     file holding the server's API token (default: the VAJRADB_TOKEN variable)
  --sampling-ms    how often the OPC UA server samples each node, in milliseconds (default: 1000)
  --publishing-ms  how often the OPC UA server sends the changes, in milliseconds (default: 1000)
  --buffer         directory of the on-disk buffer, one per connector (default: vajradb-opcua-buffer)
  --buffer-mb      largest the buffer grows while the server is unreachable (default: 1024)
  --batch-size     readings per request to the server (default: 1000)
  --batch-ms       longest a reading waits before it is sent, in milliseconds (default: 1000)";

/// The environment variable the server's token is read from when no file is given.
const TOKEN_VAR: &str = "VAJRADB_TOKEN";
/// Most data changes taken from the client stack before one sync.
const GROUP: usize = 4096;
/// How often the receiver checks for a stop while nothing changes.
const POLL: Duration = Duration::from_millis(100);
/// Longest a stop waits for the OPC UA server to close the session.
const GOODBYE: Duration = Duration::from_secs(5);
/// Least time between two reads of the server's catalog.
const CATALOG_EVERY: Duration = Duration::from_secs(10);
/// Time between two lines of counts in the log.
const REPORT_EVERY: Duration = Duration::from_secs(60);

struct Config {
    nodes: PathBuf,
    endpoint: String,
    server: String,
    sampling: u64,
    publishing: u64,
    buffer: PathBuf,
    buffer_max: u64,
    batch_size: usize,
    batch_wait: Duration,
    server_ca: Option<PathBuf>,
    token_file: Option<PathBuf>,
}

fn config() -> Result<Config, String> {
    let mut c = Config {
        nodes: PathBuf::new(),
        endpoint: "opc.tcp://127.0.0.1:4840/".into(),
        server: "http://127.0.0.1:8650".into(),
        sampling: 1000,
        publishing: 1000,
        buffer: "vajradb-opcua-buffer".into(),
        buffer_max: 1024 << 20,
        batch_size: 1000,
        batch_wait: Duration::from_secs(1),
        server_ca: None,
        token_file: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        let number = |s: String| s.parse::<u64>().map_err(|e| format!("{arg}: {e}"));
        match arg.as_str() {
            "--nodes" => c.nodes = value()?.into(),
            "--endpoint" => c.endpoint = value()?,
            "--server" => c.server = value()?,
            "--sampling-ms" => c.sampling = number(value()?)?,
            "--publishing-ms" => c.publishing = number(value()?)?.max(1),
            "--buffer" => c.buffer = value()?.into(),
            "--buffer-mb" => c.buffer_max = number(value()?)?.max(1) << 20,
            "--batch-size" => c.batch_size = number(value()?)?.max(1) as usize,
            "--batch-ms" => c.batch_wait = Duration::from_millis(number(value()?)?),
            "--server-ca" => c.server_ca = Some(value()?.into()),
            "--token-file" => c.token_file = Some(value()?.into()),
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            _ => return Err(format!("unknown argument {arg:?}\n{USAGE}")),
        }
    }
    if c.nodes.as_os_str().is_empty() {
        return Err(format!("--nodes is required\n{USAGE}"));
    }
    Ok(c)
}

/// Counts for the log.
#[derive(Default)]
struct Counts {
    received: AtomicU64,
    unreadable: AtomicU64,
    dropped: AtomicU64,
    sent: AtomicU64,
    not_in_catalog: AtomicU64,
    rejected: AtomicU64,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => {
            eprintln!("stopped; the buffer holds what the server has not taken");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let c = config()?;
    let text = std::fs::read_to_string(&c.nodes)
        .map_err(|e| format!("reading {}: {e}", c.nodes.display()))?;
    let nodes = vajradb_opcua::nodes(&text).map_err(|e| format!("{}: {e}", c.nodes.display()))?;
    let client = vajradb_connect::secret(TOKEN_VAR, c.token_file.as_deref())
        .and_then(|token| {
            vajradb_connect::Client::secured(&c.server, token, c.server_ca.as_deref())
        })
        .map_err(|e| format!("server {}: {e}", c.server))?;
    let buffer = Buffer::open(&c.buffer, c.buffer_max)
        .map_err(|e| format!("opening the buffer {}: {e}", c.buffer.display()))?;
    if buffer.bytes() > 0 {
        eprintln!(
            "the buffer holds {} bytes from before: sending them first",
            buffer.bytes()
        );
    }
    let buffer = Mutex::new(buffer);
    let counts = Counts::default();
    let stop = Arc::new(AtomicBool::new(false));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    rt.spawn(stop_on_signal(stop.clone()));
    let _guard = rt.enter();
    let session = connect(&c)?;
    let (tx, rx) = std::sync::mpsc::channel();
    let ids = nodes.iter().map(|(id, _)| id.clone()).collect();
    rt.spawn(subscribe(
        session.clone(),
        ids,
        tx,
        c.sampling,
        c.publishing,
    ));

    let tags: HashMap<NodeId, String> = nodes.into_iter().collect();
    let result = std::thread::scope(|s| {
        let sender = s.spawn(|| {
            if let Err(e) = send(&buffer, client, c.batch_size, c.batch_wait, &counts, &stop) {
                eprintln!("buffer {}: {e}", c.buffer.display());
                std::process::exit(1);
            }
        });
        let result = receive(&rx, &tags, &buffer, &counts, &stop, c.buffer_max);
        stop.store(true, Relaxed);
        sender.thread().unpark();
        result
    });
    // Everything taken is synced: close the session, so the OPC UA server frees it now rather
    // than when it times out.
    let _ = rt.block_on(tokio::time::timeout(GOODBYE, session.disconnect()));
    result.map_err(|e| format!("buffer {}: {e}", c.buffer.display()))
}

/// Resolves on Ctrl-C, or SIGTERM (how systemd stops a service), after setting `stop`.
async fn stop_on_signal(stop: Arc<AtomicBool>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
    stop.store(true, Relaxed);
}

/// A session with the endpoint (security policy None, anonymous), its event loop running on
/// the current runtime: it connects, and reconnects whenever the connection is lost, forever.
fn connect(c: &Config) -> Result<Arc<Session>, String> {
    let mut client = ClientBuilder::new()
        .application_name("VajraDB OPC UA connector")
        .application_uri("urn:vajradb-opcua")
        .product_uri("urn:vajradb-opcua")
        // ponytail: with security None the client needs no certificate, but the stack still
        // makes its PKI folders; they go in the buffer directory until encryption needs a
        // `--pki` option.
        .pki_dir(c.buffer.join("pki"))
        .create_sample_keypair(false)
        .session_retry_limit(-1)
        .session_retry_initial(Duration::from_secs(1))
        .session_retry_max(Duration::from_secs(30))
        .client()
        .map_err(|e| e.join("; "))?;
    let endpoint: EndpointDescription = (
        c.endpoint.as_str(),
        "None",
        MessageSecurityMode::None,
        UserTokenPolicy::anonymous(),
    )
        .into();
    let (session, event_loop) = client
        .connect_to_endpoint_directly(endpoint, IdentityToken::Anonymous)
        .map_err(|e| format!("--endpoint {}: {e}", c.endpoint))?;
    tokio::spawn(watch(event_loop, session.clone(), c.endpoint.clone()));
    Ok(session)
}

/// Runs the session's event loop, logging when the connection is lost and comes back.
async fn watch(
    event_loop: SessionEventLoop<TcpConnector>,
    session: Arc<Session>,
    endpoint: String,
) {
    let events = event_loop.enter();
    futures::pin_mut!(events);
    while let Some(event) = events.next().await {
        match event {
            Ok(SessionPollResult::ConnectionLost(s)) => {
                eprintln!("OPC UA server {endpoint}: connection lost ({s}); reconnecting");
            }
            Ok(SessionPollResult::Reconnected(_)) => {
                eprintln!("OPC UA server {endpoint}: connected");
                // async-opcua 0.19 starts a reconnected session's publishing loop idle, after
                // the subscription was transferred or recreated: without a nudge it never asks
                // for data again.
                session.trigger_publish_now();
            }
            Ok(_) => {}
            Err(s) => eprintln!("OPC UA server {endpoint}: {s}"),
        }
    }
}

/// Subscribes to `nodes`, retrying until the OPC UA server takes the subscription, and prints
/// `subscribed to N of M nodes` once it has. Data changes go to `tx`. The client stack keeps
/// the subscription across reconnects (transferring or recreating it).
async fn subscribe(
    session: Arc<Session>,
    nodes: Vec<NodeId>,
    tx: Sender<(NodeId, DataValue)>,
    sampling: u64,
    publishing: u64,
) {
    let mut backoff = Duration::from_secs(1);
    loop {
        session.wait_for_connection().await;
        match try_subscribe(&session, &nodes, tx.clone(), sampling, publishing).await {
            Ok(ok) => {
                println!("subscribed to {ok} of {} nodes", nodes.len());
                return;
            }
            Err(e) => {
                eprintln!("subscribing: {e}; retrying in {backoff:?}");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
    }
}

/// One attempt at [`subscribe`]: the number of nodes subscribed to. Nodes the server refuses
/// (an unknown node id, say) are logged and left out.
async fn try_subscribe(
    session: &Session,
    nodes: &[NodeId],
    tx: Sender<(NodeId, DataValue)>,
    sampling: u64,
    publishing: u64,
) -> Result<usize, String> {
    let on_change = DataChangeCallback::new(move |dv, item| {
        // Fails only while stopping, when nothing more is taken.
        let _ = tx.send((item.item_to_monitor().node_id.clone(), dv));
    });
    // Keep-alive after 10 quiet publishing intervals; the server keeps the subscription for
    // 60 intervals without the client, so a short outage transfers it rather than recreating.
    let id = session
        .create_subscription(
            Duration::from_millis(publishing),
            60,
            10,
            0,
            0,
            true,
            on_change,
        )
        .await
        .map_err(|e| e.to_string())?;
    // Room for every sample in two publishing intervals, so none is dropped on the server when
    // a publish is late.
    let queue = (2 * publishing.div_ceil(sampling.max(1))).clamp(2, 1000) as u32;
    let items = nodes
        .iter()
        .map(|n| {
            let mut r = MonitoredItemCreateRequest::from(n.clone());
            r.requested_parameters.sampling_interval = sampling as f64;
            r.requested_parameters.queue_size = queue;
            r.requested_parameters.discard_oldest = true;
            r
        })
        .collect();
    let created = match session
        .create_monitored_items(id, TimestampsToReturn::Both, items)
        .await
    {
        Ok(created) => created,
        Err(e) => {
            let _ = session.delete_subscription(id).await;
            return Err(e.to_string());
        }
    };
    let mut ok = 0;
    for c in created {
        if c.result.status_code.is_good() {
            ok += 1;
        } else {
            let node = &c.item_to_monitor.node_id;
            eprintln!("node {node}: not subscribed: {}", c.result.status_code);
        }
    }
    Ok(ok)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Appends the data changes from `rx` to the buffer as readings, syncing once per group, until
/// `stop`. Values that are not readings are counted, and logged once per tag. Returns an error
/// only if the buffer fails.
fn receive(
    rx: &Receiver<(NodeId, DataValue)>,
    tags: &HashMap<NodeId, String>,
    buffer: &Mutex<Buffer>,
    counts: &Counts,
    stop: &AtomicBool,
    buffer_max: u64,
) -> io::Result<()> {
    let mut reported = HashSet::new();
    let mut full = false;
    while !stop.load(Relaxed) {
        let first = match rx.recv_timeout(POLL) {
            Ok(first) => first,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                std::thread::sleep(POLL);
                continue;
            }
        };
        let now = now_ms();
        let mut readings = vec![];
        for (node, dv) in std::iter::once(first).chain(rx.try_iter().take(GROUP)) {
            let Some(tag) = tags.get(&node) else { continue };
            match vajradb_opcua::reading(tag, &dv, now) {
                Some(r) => readings.push(r),
                None => {
                    counts.unreadable.fetch_add(1, Relaxed);
                    if reported.insert(tag.clone()) {
                        eprintln!(
                            "skipping values of node {node} (tag {tag:?}) that are not a number \
                             or a Boolean, such as {:?}",
                            dv.value
                        );
                    }
                }
            }
        }
        let n = readings.len() as u64;
        if n == 0 {
            continue;
        }
        let mut b = buffer.lock().unwrap();
        if b.append(&readings)? {
            b.sync()?;
            counts.received.fetch_add(n, Relaxed);
            if full {
                eprintln!("the buffer has room again");
                full = false;
            }
        } else {
            counts.dropped.fetch_add(n, Relaxed);
            if !full {
                eprintln!(
                    "BUFFER FULL ({} MB): dropping new readings until the server takes some",
                    buffer_max >> 20
                );
                full = true;
            }
        }
    }
    Ok(())
}

/// Sends the buffer's readings to the server in batches of about `size`, oldest first, until
/// `stop`, and removes from the buffer each batch the server takes or rejects. Readings of tags
/// not in the catalog are dropped. After a batch smaller than `size` it waits `wait` for more.
fn send(
    buffer: &Mutex<Buffer>,
    client: vajradb_connect::Client,
    size: usize,
    wait: Duration,
    counts: &Counts,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut s = SendState {
        client,
        catalog: HashSet::new(),
        read_at: None,
        reported: HashSet::new(),
        counts,
        stop,
    };
    let mut report = Instant::now() + REPORT_EVERY;
    while !stop.load(Relaxed) {
        let (batch, mark) = buffer.lock().unwrap().peek(size)?;
        let n = batch.len();
        if n > 0 {
            if !s.deliver(batch) {
                return Ok(()); // Stopped: the batch stays in the buffer.
            }
            buffer.lock().unwrap().ack(mark)?;
        }
        if Instant::now() >= report {
            report = Instant::now() + REPORT_EVERY;
            let n = |a: &AtomicU64| a.load(Relaxed);
            eprintln!(
                "readings: {} received, {} sent, {} skipped (tag not in the catalog), \
                 {} rejected by the server, {} dropped (buffer full); {} values not a number \
                 or a Boolean; {} bytes buffered",
                n(&counts.received),
                n(&counts.sent),
                n(&counts.not_in_catalog),
                n(&counts.rejected),
                n(&counts.dropped),
                n(&counts.unreadable),
                buffer.lock().unwrap().bytes(),
            );
        }
        if n < size {
            std::thread::park_timeout(wait);
        }
    }
    Ok(())
}

// ponytail: the sender is a copy of vajradb-mqtt's; move it into vajradb-connect when a third
// connector needs it.
struct SendState<'a> {
    client: vajradb_connect::Client,
    catalog: HashSet<String>,
    /// When the catalog was last read.
    read_at: Option<Instant>,
    /// Tags reported as not in the catalog, so each is logged once.
    reported: HashSet<String>,
    counts: &'a Counts,
    stop: &'a AtomicBool,
}

impl SendState<'_> {
    /// Sends the batch, retrying until the server takes it or rejects it. Returns `false` if
    /// stopped first: the server may or may not have it.
    fn deliver(&mut self, mut batch: Vec<Reading>) -> bool {
        let stale = self.read_at.is_none_or(|t| t.elapsed() >= CATALOG_EVERY);
        if stale && batch.iter().any(|r| !self.catalog.contains(&r.tag)) && !self.read_catalog() {
            return false;
        }
        let before = batch.len();
        batch.retain(|r| {
            let known = self.catalog.contains(&r.tag);
            if !known && self.reported.insert(r.tag.clone()) {
                eprintln!("skipping tag {:?}: not in the server's catalog", r.tag);
            }
            known
        });
        let skipped = (before - batch.len()) as u64;
        self.counts.not_in_catalog.fetch_add(skipped, Relaxed);
        let mut backoff = Duration::from_secs(1);
        while !batch.is_empty() {
            match self.client.send(&batch) {
                Ok(()) => {
                    self.counts.sent.fetch_add(batch.len() as u64, Relaxed);
                    break;
                }
                Err(Error::Rejected(e)) => {
                    eprintln!("server rejected a batch of {} readings: {e}", batch.len());
                    self.counts.rejected.fetch_add(batch.len() as u64, Relaxed);
                    self.read_at = None; // A tag may have gone: read the catalog again.
                    break;
                }
                Err(e @ Error::Failed(_)) => {
                    eprintln!("sending to the server {e}; retrying in {backoff:?}");
                    if !self.pause(&mut backoff) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Reads the catalog, retrying until the server answers. Returns `false` if stopped first.
    fn read_catalog(&mut self) -> bool {
        let mut backoff = Duration::from_secs(1);
        loop {
            match self.client.tags() {
                Ok(tags) => {
                    self.catalog = tags;
                    self.read_at = Some(Instant::now());
                    return true;
                }
                Err(e) => {
                    eprintln!("reading the server's catalog {e}; retrying in {backoff:?}");
                    if !self.pause(&mut backoff) {
                        return false;
                    }
                }
            }
        }
    }

    /// Waits `backoff`, or less if stopped, and doubles it up to 30 seconds. Returns `false`
    /// if stopped.
    fn pause(&self, backoff: &mut Duration) -> bool {
        std::thread::park_timeout(*backoff);
        *backoff = (*backoff * 2).min(Duration::from_secs(30));
        !self.stop.load(Relaxed)
    }
}
