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
//! On SIGHUP it rereads the node list: it subscribes to the nodes added, drops those removed
//! and keeps the others as they are. `vajradb-opcua browse` lists a server's variables in the
//! node-list format instead (`src/browse.rs`), chosen and named by rules if given, and only
//! those not in a node list with `--known`, for review.
//!
//! Usage: see `USAGE` and `BROWSE_USAGE`, and the user guide (docs/user/opcua.md).

mod browse;

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use opcua::client::transport::TcpConnector;
use opcua::client::{
    ClientBuilder, DataChangeCallback, IdentityToken, Session, SessionEventLoop, SessionPollResult,
};
use opcua::types::{
    DataValue, EndpointDescription, MessageSecurityMode, MonitoredItemCreateRequest, NodeId,
    StatusCode, TimestampsToReturn, UserTokenPolicy,
};
use tokio::sync::Notify;
use vajradb_connect::{Buffer, Counts, Reading};

const USAGE: &str = "usage: vajradb-opcua --nodes FILE [--endpoint URL] [--server URL] \
[--sampling-ms MS] [--publishing-ms MS] [--buffer DIR] [--buffer-mb MB] [--batch-size N] \
[--batch-ms MS] [--server-ca FILE] [--token-file FILE] [--name NAME] [--health-ms MS]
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
  --batch-ms       longest a reading waits before it is sent, in milliseconds (default: 1000)
  --name           the connector's name in its health tags, _vajradb/connector/NAME/...
                   (default: vajradb-opcua@HOST)
  --health-ms      how often it writes its health tags, in milliseconds; 0 for never (default:
                   60000)
On SIGHUP it rereads the node list. To list a server's variables: vajradb-opcua browse --help";

const BROWSE_USAGE: &str = "usage: vajradb-opcua browse [--endpoint URL] [--root NODE] \
[--depth N] [--max-nodes N] [--rules FILE] [--known FILE] [--metadata FILE]
Prints the variables below NODE as a node list (`node id<TAB>tag`), the tag suggested from each
variable's browse path, or chosen and named by rules. Variables the server says are not numbers
or Booleans, and arrays, are left out.
  --endpoint   OPC UA server to browse (default: opc.tcp://127.0.0.1:4840/)
  --root       node to start from (default: i=85, the Objects folder)
  --depth      levels to go down at most (default: 10)
  --max-nodes  nodes to visit at most, objects and variables (default: 100000)
  --rules      rules choosing the variables and naming their tags, one per line: `include` or
               `exclude`, then tab-separated `path=GLOB`, `name=GLOB`, `type=NODE`,
               `datatype=NODE` or a standard name (`Double`) and `tag=TEMPLATE`; types match
               their subtypes too; the first rule a variable matches decides
  --known      a node list (the connector's): only variables not in it are printed, with tags
               it does not use, for review
  --metadata   also write each variable's description and engineering unit, where the server
               has them, to FILE as tag metadata (`tag<TAB>description<TAB>unit`), which
               `vajradb-cli metadata FILE` loads into the server's catalog";

/// The environment variable the server's token is read from when no file is given.
const TOKEN_VAR: &str = "VAJRADB_TOKEN";
/// Longest a stop waits for the OPC UA server to close the session.
const GOODBYE: Duration = Duration::from_secs(5);
/// The OPC UA server's name in the health tags: `_vajradb/connector/<name>/endpoint/connected`.
const ENDPOINT: &str = "endpoint";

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
    name: String,
    health: Duration,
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
        name: vajradb_connect::default_name("vajradb-opcua"),
        health: Duration::from_secs(60),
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
            "--name" => c.name = value()?,
            "--health-ms" => c.health = Duration::from_millis(number(value()?)?),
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
    vajradb_connect::check_name(&c.name).map_err(|e| format!("--name: {e}"))?;
    Ok(c)
}

fn main() -> ExitCode {
    let browsing = std::env::args().nth(1).as_deref() == Some("browse");
    match if browsing { run_browse() } else { run() } {
        Ok(()) => {
            if !browsing {
                eprintln!("stopped; the buffer holds what the server has not taken");
            }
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
    let counts = Arc::new(Counts::default());
    counts.source(ENDPOINT, vajradb_connect::BAD_NOT_CONNECTED);
    let stop = Arc::new(AtomicBool::new(false));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    rt.spawn(stop_on_signal(stop.clone()));
    let _guard = rt.enter();
    // ponytail: with security None the client needs no certificate, but the stack still makes
    // its PKI folders; they go in the buffer directory until encryption needs a `--pki` option.
    let pki = c.buffer.join("pki");
    let (session, reconnected) = connect(&c.endpoint, &pki, Some(counts.clone()))?;
    let (tx, rx) = std::sync::mpsc::channel();
    // The node list, replaced as a whole when it is reloaded (SIGHUP).
    let tags: Tags = Arc::new(Mutex::new(nodes.into_iter().collect()));
    rt.spawn(subscribe(
        session.clone(),
        reconnected,
        tags.clone(),
        c.nodes.clone(),
        tx,
        c.sampling,
        c.publishing,
    ));

    let result = std::thread::scope(|s| {
        if !c.health.is_zero() {
            s.spawn(|| {
                let written = vajradb_connect::health(&buffer, &counts, &c.name, c.health, &stop);
                if let Err(e) = written {
                    eprintln!("buffer {}: {e}", c.buffer.display());
                    std::process::exit(1);
                }
            });
        }
        let sender = s.spawn(|| {
            let unreadable = "values not a number or a Boolean";
            let (size, wait) = (c.batch_size, c.batch_wait);
            let sent =
                vajradb_connect::send(&buffer, client, size, wait, &counts, &stop, unreadable);
            if let Err(e) = sent {
                eprintln!("buffer {}: {e}", c.buffer.display());
                std::process::exit(1);
            }
        });
        let mut reported = HashSet::new();
        let result = vajradb_connect::receive(&rx, &buffer, &counts, &stop, |changes| {
            readings(changes, &tags, &mut reported, &counts)
        });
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

/// `vajradb-opcua browse`: prints the variables below a node as a node list (see
/// `BROWSE_USAGE`), and to standard error how many, and whether a limit stopped it early.
fn run_browse() -> Result<(), String> {
    let mut endpoint = "opc.tcp://127.0.0.1:4840/".to_string();
    let mut root = NodeId::objects_folder_id();
    let (mut depth, mut max) = (10, 100_000);
    let mut metadata = None;
    let (mut rules, mut known) = (vec![], vec![]);
    let read = |option: &str, file: &str| {
        std::fs::read_to_string(file).map_err(|e| format!("{option} {file}: {e}"))
    };
    let mut args = std::env::args().skip(2);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        let number = |s: String| s.parse::<usize>().map_err(|e| format!("{arg}: {e}"));
        match arg.as_str() {
            "--endpoint" => endpoint = value()?,
            "--root" => {
                let v = value()?;
                root = v
                    .parse()
                    .map_err(|_| format!("--root: {v:?} is not a node id"))?;
            }
            "--depth" => depth = number(value()?)?,
            "--max-nodes" => max = number(value()?)?,
            "--metadata" => metadata = Some(value()?),
            "--rules" => {
                let file = value()?;
                rules = vajradb_opcua::rules(&read(&arg, &file)?)
                    .map_err(|e| format!("--rules {file}: {e}"))?;
            }
            "--known" => {
                let file = value()?;
                known = vajradb_opcua::nodes(&read(&arg, &file)?)
                    .map_err(|e| format!("--known {file}: {e}"))?;
            }
            "-h" | "--help" => {
                println!("{BROWSE_USAGE}");
                std::process::exit(0);
            }
            _ => return Err(format!("unknown argument {arg:?}\n{BROWSE_USAGE}")),
        }
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let pki = std::env::temp_dir().join("vajradb-opcua-pki");
        let (session, _) = connect(&endpoint, &pki, None)?;
        tokio::time::timeout(CONNECT, session.wait_for_connection())
            .await
            .map_err(|_| format!("--endpoint {endpoint}: no connection within {CONNECT:?}"))?;
        let found = async {
            browse::subtypes(&session, &mut rules).await?;
            let (found, stopped) = browse::browse(&session, &root, depth, max).await?;
            let about = match metadata {
                Some(_) => browse::about(&session, &found).await?,
                None => vec![],
            };
            Ok::<_, String>((found, stopped, about))
        }
        .await;
        let _ = tokio::time::timeout(GOODBYE, session.disconnect()).await;
        let (found, stopped, about) = found?;
        let tagged = browse::tags(&found, &rules, &known);
        if let Some(file) = &metadata {
            let mut text = format!(
                "# tag\tdescription\tunit: tag metadata from {endpoint}; load it with \
                 vajradb-cli metadata\n"
            );
            for line in browse::metadata_lines(&about, &tagged) {
                text += &line;
                text.push('\n');
            }
            std::fs::write(file, text).map_err(|e| format!("--metadata {file}: {e}"))?;
        }
        let new = if known.is_empty() {
            ""
        } else {
            " not in --known"
        };
        println!("# node id\ttag: the variables below {root} on {endpoint}{new}");
        for line in browse::lines(&found, &tagged) {
            println!("{line}");
        }
        eprintln!("{} variables", tagged.len());
        if stopped {
            eprintln!(
                "stopped at --depth {depth} or --max-nodes {max}: there may be more; browse \
                 further down with --root, or raise the limits"
            );
        }
        Ok(())
    })
}

/// Longest `browse` waits to connect.
const CONNECT: Duration = Duration::from_secs(10);

/// A session with `endpoint` (security policy None, anonymous), its event loop running on the
/// current runtime: it connects, and reconnects whenever the connection is lost, forever. The
/// client stack's certificate folders go in `pki`. The `Notify` is notified each time the
/// session connects, once the client stack has moved or recreated the subscriptions. The
/// connection's state goes to `counts`, if given, as the source [`ENDPOINT`].
fn connect(
    endpoint: &str,
    pki: &Path,
    counts: Option<Arc<Counts>>,
) -> Result<(Arc<Session>, Arc<Notify>), String> {
    let mut client = ClientBuilder::new()
        .application_name("VajraDB OPC UA connector")
        .application_uri("urn:vajradb-opcua")
        .product_uri("urn:vajradb-opcua")
        .pki_dir(pki)
        .create_sample_keypair(false)
        .session_retry_limit(-1)
        .session_retry_initial(Duration::from_secs(1))
        .session_retry_max(Duration::from_secs(30))
        .client()
        .map_err(|e| e.join("; "))?;
    let description: EndpointDescription = (
        endpoint,
        "None",
        MessageSecurityMode::None,
        UserTokenPolicy::anonymous(),
    )
        .into();
    let (session, event_loop) = client
        .connect_to_endpoint_directly(description, IdentityToken::Anonymous)
        .map_err(|e| format!("--endpoint {endpoint}: {e}"))?;
    let reconnected = Arc::new(Notify::new());
    let watching = watch(
        event_loop,
        session.clone(),
        reconnected.clone(),
        endpoint.to_string(),
        counts,
    );
    tokio::spawn(watching);
    Ok((session, reconnected))
}

/// Runs the session's event loop, logging when the connection is lost and comes back,
/// notifying `reconnected` when it is back, and setting the source [`ENDPOINT`] in `counts`.
async fn watch(
    event_loop: SessionEventLoop<TcpConnector>,
    session: Arc<Session>,
    reconnected: Arc<Notify>,
    endpoint: String,
    counts: Option<Arc<Counts>>,
) {
    let state = |s: StatusCode| {
        if let Some(counts) = &counts {
            counts.source(ENDPOINT, s.bits());
        }
    };
    let down = |s: StatusCode| match s.is_bad() {
        true => s,
        false => StatusCode::from(vajradb_connect::BAD_NOT_CONNECTED),
    };
    let events = event_loop.enter();
    futures::pin_mut!(events);
    while let Some(event) = events.next().await {
        match event {
            Ok(SessionPollResult::ConnectionLost(s)) => {
                state(down(s));
                eprintln!("OPC UA server {endpoint}: connection lost ({s}); reconnecting");
            }
            Ok(SessionPollResult::ReconnectFailed(s)) => state(down(s)),
            Ok(SessionPollResult::Reconnected(_)) => {
                state(StatusCode::Good);
                eprintln!("OPC UA server {endpoint}: connected");
                // async-opcua 0.19 starts a reconnected session's publishing loop idle, after
                // the subscription was transferred or recreated: without a nudge it never asks
                // for data again.
                session.trigger_publish_now();
                reconnected.notify_one();
            }
            Ok(_) => {}
            Err(s) => eprintln!("OPC UA server {endpoint}: {s}"),
        }
    }
}

/// The first wait before refused nodes are asked for again, doubled after each refusal up to
/// [`RETRY_MAX`] and back to this after each reconnect; also how often a subscription with
/// every node is checked, to catch nodes the client stack could not recreate after a reconnect.
const RETRY_MIN: Duration = Duration::from_secs(5);
/// The longest wait between two tries at refused nodes.
const RETRY_MAX: Duration = Duration::from_secs(60);

/// The node list: each node's tag.
type Tags = Arc<Mutex<HashMap<NodeId, String>>>;

/// Keeps the subscription to the nodes in `tags` for as long as the connector runs: creates it
/// once the OPC UA server takes it, and prints `subscribed to N of M nodes` after the first try
/// at the nodes. Nodes the server refuses (an unknown node id, say) are logged and asked for
/// again, after [`RETRY_MIN`] then doubling up to [`RETRY_MAX`], until the server takes them;
/// and so are nodes the client stack could not subscribe to again after a reconnect. Each
/// reconnect (`reconnected`) asks at once, and the waits start again from [`RETRY_MIN`]. On
/// SIGHUP it rereads the node list from `path` ([`reload`]) and subscribes at once to the nodes
/// added and drops those removed. Data changes go to `tx`.
async fn subscribe(
    session: Arc<Session>,
    reconnected: Arc<Notify>,
    tags: Tags,
    path: PathBuf,
    tx: Sender<(NodeId, DataValue)>,
    sampling: u64,
    publishing: u64,
) {
    let mut refused = HashMap::new();
    let mut first = true;
    let mut wait = RETRY_MIN;
    let mut hangup = hangups();
    loop {
        session.wait_for_connection().await;
        let nodes: HashSet<NodeId> = tags.lock().unwrap().keys().cloned().collect();
        refused.retain(|n, _| nodes.contains(n));
        match sync(&session, &nodes, &mut refused, &tx, sampling, publishing).await {
            Ok(()) if first => {
                let n = nodes.len();
                println!("subscribed to {} of {n} nodes", n - refused.len());
                first = false;
            }
            Ok(()) => {}
            Err(e) => eprintln!("subscribing: {e}; retrying in {wait:?}"),
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {
                wait = if refused.is_empty() && !first {
                    RETRY_MIN
                } else {
                    (wait * 2).min(RETRY_MAX)
                };
            }
            _ = hangup.recv() => {
                reload(&path, &tags);
                wait = RETRY_MIN;
            }
            _ = reconnected.notified() => wait = RETRY_MIN,
        }
    }
}

/// A receiver of SIGHUPs: `recv` resolves on each. Never resolves where there are no signals.
fn hangups() -> tokio::sync::mpsc::UnboundedReceiver<()> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    #[cfg(unix)]
    tokio::spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let mut hup = signal(SignalKind::hangup()).expect("SIGHUP handler");
        while hup.recv().await.is_some() && tx.send(()).is_ok() {}
    });
    #[cfg(not(unix))]
    std::mem::forget(tx);
    rx
}

/// Rereads the node list from `path` into `tags`, logging each node added, removed or given
/// another tag. A list that cannot be read or does not parse is refused, with the reason (the
/// line, for a bad line), and `tags` is kept as it was.
fn reload(path: &Path, tags: &Mutex<HashMap<NodeId, String>>) {
    let new = std::fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|text| vajradb_opcua::nodes(&text));
    let new: HashMap<NodeId, String> = match new {
        Ok(new) => new.into_iter().collect(),
        Err(e) => {
            eprintln!(
                "reloading {}: {e}; keeping the node list as it was",
                path.display()
            );
            return;
        }
    };
    let mut tags = tags.lock().unwrap();
    let (mut added, mut retagged) = (0, 0);
    for (node, tag) in &new {
        match tags.get(node) {
            None => {
                eprintln!("node {node}: added, tag {tag:?}");
                added += 1;
            }
            Some(old) if old != tag => {
                eprintln!("node {node}: tag {old:?} is now {tag:?}");
                retagged += 1;
            }
            Some(_) => {}
        }
    }
    let removed = tags.keys().filter(|n| !new.contains_key(*n)).count();
    for (node, tag) in tags.iter().filter(|(n, _)| !new.contains_key(*n)) {
        eprintln!("node {node}: removed, tag {tag:?}");
    }
    eprintln!(
        "reloaded {}: {} nodes, {added} added, {removed} removed, {retagged} with another tag",
        path.display(),
        new.len()
    );
    *tags = new;
}

/// One pass of [`subscribe`]: creates the subscription if the session has none, deletes the
/// monitored items of nodes no longer listed, then asks for the monitored items of the nodes it
/// lacks. Duplicates, a second subscription or a second monitored item for a node (which a pass
/// overlapping the client stack's recreation of the subscription after a reconnect could
/// leave), are deleted ([`Held`]). `refused` holds the nodes the server refused, with
/// why: a node is logged when it is first refused (or refused for a new reason) and when the
/// server finally takes it.
async fn sync(
    session: &Session,
    nodes: &HashSet<NodeId>,
    refused: &mut HashMap<NodeId, StatusCode>,
    tx: &Sender<(NodeId, DataValue)>,
    sampling: u64,
    publishing: u64,
) -> Result<(), String> {
    // The client stack recreates the subscription (with a new id) after a reconnect, so it is
    // looked up on each pass.
    let held = {
        let state = session.subscription_state().lock();
        let ids = state.subscription_ids().unwrap_or_default();
        let subscriptions = ids.iter().filter_map(|&id| state.get(id)).map(|s| {
            let items = s
                .monitored_items()
                .map(|m| (m.item_to_monitor().node_id.clone(), m.id()));
            (s.subscription_id(), items.collect())
        });
        Held::of(subscriptions.collect())
    };
    if !held.extra_subscriptions.is_empty() {
        eprintln!(
            "deleting {} duplicate subscription(s)",
            held.extra_subscriptions.len()
        );
        session
            .delete_subscriptions(&held.extra_subscriptions)
            .await
            .map_err(|e| e.to_string())?;
    }
    if !held.extra_items.is_empty() {
        eprintln!(
            "deleting {} duplicate monitored item(s)",
            held.extra_items.len()
        );
    }
    let (id, have) = match held.kept {
        Some(kept) => kept,
        None => (
            create_subscription(session, tx.clone(), publishing).await?,
            HashMap::new(),
        ),
    };
    let dropped: Vec<u32> = have
        .iter()
        .filter(|(n, _)| !nodes.contains(*n))
        .map(|(_, &item)| item)
        .chain(held.extra_items)
        .collect();
    if !dropped.is_empty() {
        session
            .delete_monitored_items(id, &dropped)
            .await
            .map_err(|e| e.to_string())?;
    }
    let missing: Vec<&NodeId> = nodes.iter().filter(|n| !have.contains_key(*n)).collect();
    if missing.is_empty() {
        return Ok(());
    }
    // Room for every sample in two publishing intervals, so none is dropped on the server when
    // a publish is late.
    let queue = (2 * publishing.div_ceil(sampling.max(1))).clamp(2, 1000) as u32;
    let items = missing
        .iter()
        .map(|&n| {
            let mut r = MonitoredItemCreateRequest::from(n.clone());
            r.requested_parameters.sampling_interval = sampling as f64;
            r.requested_parameters.queue_size = queue;
            r.requested_parameters.discard_oldest = true;
            r
        })
        .collect();
    let created = session
        .create_monitored_items(id, TimestampsToReturn::Both, items)
        .await
        .map_err(|e| e.to_string())?;
    for c in created {
        let node = c.item_to_monitor.node_id;
        let status = c.result.status_code;
        if status.is_good() {
            if refused.remove(&node).is_some() {
                eprintln!("node {node}: subscribed");
            }
        } else if refused.insert(node.clone(), status) != Some(status) {
            eprintln!("node {node}: refused by the OPC UA server ({status}); asking again later");
        }
    }
    Ok(())
}

/// The subscriptions the client stack holds, sorted into the one a pass works on and the
/// duplicates it deletes.
#[derive(Debug, PartialEq)]
struct Held {
    /// The subscription with the most monitored items (the lowest id of equals), with one
    /// monitored item per node (the lowest id); none if the stack holds no subscription.
    kept: Option<(u32, HashMap<NodeId, u32>)>,
    /// Every other subscription.
    extra_subscriptions: Vec<u32>,
    /// The kept subscription's other monitored items for a node it already has one for.
    extra_items: Vec<u32>,
}

impl Held {
    /// Sorts `subscriptions`, each an id and its monitored items as (node, item id).
    fn of(mut subscriptions: Vec<(u32, Vec<(NodeId, u32)>)>) -> Held {
        subscriptions.sort_by_key(|(id, items)| (std::cmp::Reverse(items.len()), *id));
        let mut rest = subscriptions.into_iter();
        let Some((id, mut items)) = rest.next() else {
            return Held {
                kept: None,
                extra_subscriptions: vec![],
                extra_items: vec![],
            };
        };
        items.sort_by_key(|&(_, item)| item);
        let (mut have, mut extra_items) = (HashMap::new(), vec![]);
        for (node, item) in items {
            match have.entry(node) {
                Entry::Occupied(_) => extra_items.push(item),
                Entry::Vacant(e) => {
                    e.insert(item);
                }
            }
        }
        Held {
            kept: Some((id, have)),
            extra_subscriptions: rest.map(|(id, _)| id).collect(),
            extra_items,
        }
    }
}

/// Creates the subscription, its data changes going to `tx`, and returns its id.
async fn create_subscription(
    session: &Session,
    tx: Sender<(NodeId, DataValue)>,
    publishing: u64,
) -> Result<u32, String> {
    let on_change = DataChangeCallback::new(move |dv, item| {
        // Fails only while stopping, when nothing more is taken.
        let _ = tx.send((item.item_to_monitor().node_id.clone(), dv));
    });
    // Keep-alive after 10 quiet publishing intervals; the server keeps the subscription for
    // 60 intervals without the client, so a short outage transfers it rather than recreating.
    session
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
        .map_err(|e| e.to_string())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// The readings among data changes, as of `now` for those without a time. Values that are not
/// readings are counted, and logged once per tag (`reported`).
fn readings(
    changes: Vec<(NodeId, DataValue)>,
    tags: &Mutex<HashMap<NodeId, String>>,
    reported: &mut HashSet<String>,
    counts: &Counts,
) -> Vec<Reading> {
    let now = now_ms();
    let mut readings = vec![];
    let tags = tags.lock().unwrap();
    for (node, dv) in changes {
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
    readings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicates_are_found() {
        let n = |s: &str| NodeId::new(2, s);
        assert_eq!(
            Held::of(vec![]),
            Held {
                kept: None,
                extra_subscriptions: vec![],
                extra_items: vec![],
            }
        );
        // A second subscription with fewer items, and two items for node A.
        let held = Held::of(vec![
            (7, vec![(n("A"), 1)]),
            (3, vec![(n("A"), 12), (n("B"), 11), (n("A"), 10)]),
        ]);
        let have = HashMap::from([(n("A"), 10), (n("B"), 11)]);
        assert_eq!(held.kept, Some((3, have)));
        assert_eq!(held.extra_subscriptions, [7]);
        assert_eq!(held.extra_items, [12]);
        // Equals: the lowest id is kept.
        let held = Held::of(vec![(9, vec![(n("A"), 1)]), (4, vec![(n("A"), 2)])]);
        assert_eq!(held.kept.unwrap().0, 4);
        assert_eq!(held.extra_subscriptions, [9]);
    }
}
