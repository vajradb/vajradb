//! `vajradb-mqtt`: the MQTT connector. It subscribes to topics on a broker, reads plain
//! Unified Namespace topics (JSON payloads) and Sparkplug B topics (`spBv1.0/...`), and sends
//! the readings to a `vajradb-server` in batches. Readings of tags not in the server's catalog
//! are skipped and reported, never created.
//!
//! Usage: see `USAGE`, and the user guide (docs/user/mqtt.md).

use std::collections::HashSet;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rumqttc::{Client, Event, MqttOptions, Packet, QoS, SubscribeFilter};
use vajradb_connect::{Error, Reading};
use vajradb_mqtt::sparkplug::Decoder;
use vajradb_mqtt::uns;

const USAGE: &str = "usage: vajradb-mqtt [--broker HOST:PORT] [--server URL] [--topic FILTER]... \
[--client-id ID] [--batch-size N] [--batch-ms MS]
  --broker      MQTT broker to subscribe to (default: 127.0.0.1:1883)
  --server      VajraDB server to send to (default: http://127.0.0.1:8650)
  --topic       topic filter to subscribe to, repeatable (default: #)
  --client-id   MQTT client id (default: vajradb-mqtt)
  --batch-size  most readings per request to the server (default: 1000)
  --batch-ms    longest a reading waits before it is sent, in milliseconds (default: 1000)";

/// Readings received but not yet sent; when full, reading from the broker waits.
const QUEUE: usize = 100_000;
/// Least time between two reads of the server's catalog.
const CATALOG_EVERY: Duration = Duration::from_secs(10);
/// Time between two lines of counts in the log.
const REPORT_EVERY: Duration = Duration::from_secs(60);

struct Config {
    host: String,
    port: u16,
    server: String,
    topics: Vec<String>,
    client_id: String,
    batch_size: usize,
    batch_wait: Duration,
}

fn config() -> Result<Config, String> {
    let mut c = Config {
        host: "127.0.0.1".into(),
        port: 1883,
        server: "http://127.0.0.1:8650".into(),
        topics: vec![],
        client_id: "vajradb-mqtt".into(),
        batch_size: 1000,
        batch_wait: Duration::from_secs(1),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        let number = |s: String| s.parse::<u64>().map_err(|e| format!("{arg}: {e}"));
        match arg.as_str() {
            "--broker" => {
                let b = value()?;
                let (host, port) = b.rsplit_once(':').ok_or("--broker: expected HOST:PORT")?;
                c.host = host.to_string();
                c.port = port.parse().map_err(|e| format!("--broker: {e}"))?;
            }
            "--server" => c.server = value()?,
            "--topic" => c.topics.push(value()?),
            "--client-id" => c.client_id = value()?,
            "--batch-size" => c.batch_size = number(value()?)?.max(1) as usize,
            "--batch-ms" => c.batch_wait = Duration::from_millis(number(value()?)?),
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            _ => return Err(format!("unknown argument {arg:?}\n{USAGE}")),
        }
    }
    if c.topics.is_empty() {
        c.topics.push("#".into());
    }
    Ok(c)
}

/// Counts for the log.
#[derive(Default)]
struct Counts {
    received: AtomicU64,
    unreadable: AtomicU64,
    sent: AtomicU64,
    not_in_catalog: AtomicU64,
    rejected: AtomicU64,
}

fn main() -> ExitCode {
    let c = match config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let counts = Arc::new(Counts::default());
    let (tx, rx) = sync_channel(QUEUE);
    let sender = {
        let counts = counts.clone();
        let client = vajradb_connect::Client::new(&c.server);
        std::thread::spawn(move || send(rx, client, c.batch_size, c.batch_wait, &counts))
    };
    receive(&c, tx, &counts);
    // Only reached if the MQTT client stops for good; the sender sends what it holds.
    sender.join().unwrap();
    ExitCode::FAILURE
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Subscribes and turns each message into readings for the sender, reconnecting as needed.
fn receive(c: &Config, tx: SyncSender<Reading>, counts: &Counts) {
    let mut options = MqttOptions::new(&c.client_id, &c.host, c.port);
    options.set_keep_alive(Duration::from_secs(30));
    options.set_max_packet_size(16 << 20, 64 << 10);
    let (client, mut connection) = Client::new(options, 64);
    let mut sparkplug = Decoder::default();
    for event in connection.iter() {
        match event {
            // A clean session forgets subscriptions: subscribe on every connection.
            Ok(Event::Incoming(Packet::ConnAck(_))) => {
                let filters = c
                    .topics
                    .iter()
                    .map(|t| SubscribeFilter::new(t.clone(), QoS::AtLeastOnce));
                client.subscribe_many(filters).unwrap();
            }
            Ok(Event::Incoming(Packet::SubAck(_))) => {
                println!("subscribed on {}:{}", c.host, c.port);
            }
            Ok(Event::Incoming(Packet::Publish(p))) => {
                let now = now_ms();
                let readings = if Decoder::handles(&p.topic) {
                    let d = sparkplug.decode(&p.topic, &p.payload, now);
                    counts.unreadable.fetch_add(d.unreadable as u64, Relaxed);
                    d.readings
                } else if let Some(r) = uns::reading(&p.topic, &p.payload, now) {
                    vec![r]
                } else {
                    counts.unreadable.fetch_add(1, Relaxed);
                    vec![]
                };
                counts.received.fetch_add(readings.len() as u64, Relaxed);
                for r in readings {
                    if tx.send(r).is_err() {
                        return;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("broker {}:{}: {e}; reconnecting", c.host, c.port);
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

/// Sends readings in batches of up to `size`, each sent at most `wait` after its first
/// reading arrived, dropping those of tags not in the catalog.
fn send(
    rx: Receiver<Reading>,
    client: vajradb_connect::Client,
    size: usize,
    wait: Duration,
    counts: &Counts,
) {
    let mut s = Sender {
        client,
        catalog: HashSet::new(),
        read_at: None,
        reported: HashSet::new(),
        counts,
    };
    let mut batch = Vec::with_capacity(size);
    let mut due = Instant::now();
    let mut report = Instant::now() + REPORT_EVERY;
    loop {
        let timeout = if batch.is_empty() {
            report.saturating_duration_since(Instant::now())
        } else {
            due.saturating_duration_since(Instant::now())
        };
        match rx.recv_timeout(timeout) {
            Ok(r) => {
                if batch.is_empty() {
                    due = Instant::now() + wait;
                }
                batch.push(r);
                if batch.len() < size {
                    continue;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                s.flush(&mut batch);
                return;
            }
        }
        s.flush(&mut batch);
        if Instant::now() >= report {
            report = Instant::now() + REPORT_EVERY;
            let n = |a: &AtomicU64| a.load(Relaxed);
            eprintln!(
                "readings: {} received, {} sent, {} skipped (tag not in the catalog), \
                 {} rejected by the server; {} metrics or payloads unreadable",
                n(&counts.received),
                n(&counts.sent),
                n(&counts.not_in_catalog),
                n(&counts.rejected),
                n(&counts.unreadable),
            );
        }
    }
}

struct Sender<'a> {
    client: vajradb_connect::Client,
    catalog: HashSet<String>,
    /// When the catalog was last read.
    read_at: Option<Instant>,
    /// Tags reported as not in the catalog, so each is logged once.
    reported: HashSet<String>,
    counts: &'a Counts,
}

impl Sender<'_> {
    /// Sends the batch, retrying until the server takes it or rejects it, and empties it.
    fn flush(&mut self, batch: &mut Vec<Reading>) {
        if batch.is_empty() {
            return;
        }
        let stale = self.read_at.is_none_or(|t| t.elapsed() >= CATALOG_EVERY);
        if stale && batch.iter().any(|r| !self.catalog.contains(&r.tag)) {
            self.read_catalog();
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
            match self.client.send(batch) {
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
                    // ponytail: holds the batch in memory and retries; store-and-forward
                    // keeps readings on disk while the server is down.
                    eprintln!("sending to the server {e}; retrying in {backoff:?}");
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                }
            }
        }
        batch.clear();
    }

    /// Reads the catalog, retrying until the server answers.
    fn read_catalog(&mut self) {
        let mut backoff = Duration::from_secs(1);
        loop {
            match self.client.tags() {
                Ok(tags) => {
                    self.catalog = tags;
                    self.read_at = Some(Instant::now());
                    return;
                }
                Err(e) => {
                    eprintln!("reading the server's catalog {e}; retrying in {backoff:?}");
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                }
            }
        }
    }
}
