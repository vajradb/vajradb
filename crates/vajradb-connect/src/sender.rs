//! The sender every connector runs on a thread of its own: it drains the [`Buffer`] to the
//! server in batches, oldest first, skipping tags not in the server's catalog, converting
//! times from milliseconds to the server's unit and retrying with backoff while the server
//! cannot be reached.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::{Buffer, Client, Error, ROOT, Reading, Unit};

/// Least time between two reads of the server's catalog.
const CATALOG_EVERY: Duration = Duration::from_secs(10);
/// Time between two lines of counts in the log.
const REPORT_EVERY: Duration = Duration::from_secs(60);

/// A connector's counts of readings, for its log line and its [`health`](crate::health) tags.
/// The connector counts what it receives, cannot read and drops (buffer full), and sets its
/// sources' state; [`send`] counts the rest.
#[derive(Default)]
pub struct Counts {
    pub received: AtomicU64,
    pub unreadable: AtomicU64,
    pub dropped: AtomicU64,
    pub sent: AtomicU64,
    pub not_in_catalog: AtomicU64,
    pub rejected: AtomicU64,
    /// When the server last took a batch, in milliseconds since the epoch; 0 before then.
    pub last_sent: AtomicI64,
    /// Each source's (broker, OPC UA server, device) state, by its name in the health tags:
    /// 0 while connected, else the OPC UA Bad code saying why not.
    pub sources: Mutex<BTreeMap<String, u32>>,
}

impl Counts {
    /// Sets the state of source `name`: `q` 0 while connected, else an OPC UA Bad code, such
    /// as [`BAD_NOT_CONNECTED`](crate::BAD_NOT_CONNECTED) when the reason is not known.
    pub fn source(&self, name: &str, q: u32) {
        self.sources.lock().unwrap().insert(name.to_string(), q);
    }
}

/// Sends the buffer's readings to the server in batches of about `size`, oldest first, until
/// `stop`, and removes from the buffer each batch the server takes or rejects. Readings of tags
/// not in the catalog are dropped, except that a tag under [`ROOT`] (a health tag) is first
/// defined, lossless, if the server lets the client (an `admin` token, or no tokens); once it
/// refuses, nothing more is defined until the connector restarts. Health readings go in requests of their own, after the batch's
/// other readings, and are dropped on 403 (a token that may not write them), logged once
/// until the server takes them again; the other readings are retried on 401 and 403. Times, milliseconds in the buffer, are sent in the unit the
/// server gives with its catalog (rounded down to a second for seconds); a time that does not
/// fit in the unit is dropped, counted as rejected. After a batch smaller than `size` it waits `wait` for more,
/// or until its thread is unparked. Every minute it logs `counts`, naming the unreadable ones
/// `unreadable` (such as "metrics or payloads unreadable"). Returns an error only if the
/// buffer fails; on `stop` mid-batch, the batch stays in the buffer.
pub fn send(
    buffer: &Mutex<Buffer>,
    client: Client,
    size: usize,
    wait: Duration,
    counts: &Counts,
    stop: &AtomicBool,
    unreadable: &str,
) -> io::Result<()> {
    let mut s = Sender {
        client,
        catalog: HashSet::new(),
        unit: Unit::Milliseconds,
        read_at: None,
        reported: HashSet::new(),
        may_define: true,
        health_refused: false,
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
                 {} rejected by the server, {} dropped (buffer full); {} {unreadable}; \
                 {} bytes buffered",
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

struct Sender<'a> {
    client: Client,
    catalog: HashSet<String>,
    /// The server's time unit, read with the catalog.
    unit: Unit,
    /// When the catalog was last read.
    read_at: Option<Instant>,
    /// Tags reported as not in the catalog, so each is logged once.
    reported: HashSet<String>,
    /// Whether to define health tags missing from the catalog: until the server refuses one.
    may_define: bool,
    /// Whether the server answered the last health readings with 403.
    health_refused: bool,
    counts: &'a Counts,
    stop: &'a AtomicBool,
}

impl Sender<'_> {
    /// Sends the batch, retrying until the server takes it or rejects it. Returns `false` if
    /// stopped first: the server may or may not have it.
    fn deliver(&mut self, mut batch: Vec<Reading>) -> bool {
        let stale = self.read_at.is_none_or(|t| t.elapsed() >= CATALOG_EVERY);
        if stale && batch.iter().any(|r| !self.catalog.contains(&r.tag)) && !self.read_catalog() {
            return false;
        }
        if self.may_define {
            self.define_health(&batch);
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
        // ponytail: the buffer holds milliseconds, so a server in us or ns gets whole
        // milliseconds; buffer a finer unit if a source needs sub-millisecond times.
        let unit = self.unit;
        batch.retain_mut(|r| match unit.from_millis(r.t) {
            Some(t) => {
                r.t = t;
                true
            }
            None => {
                eprintln!(
                    "dropping a reading of {:?}: its time does not fit in {unit:?}",
                    r.tag
                );
                self.counts.rejected.fetch_add(1, Relaxed);
                false
            }
        });
        // Health readings go in requests of their own, so a token that may not write them
        // (403) holds up nothing else.
        let (health, readings) = batch.into_iter().partition(|r| r.tag.starts_with(ROOT));
        if !self.post(readings, false) {
            return false;
        }
        // ponytail: stopped while health retries, the batch is acked: its health readings are
        // lost rather than its readings sent twice.
        self.post(health, true);
        true
    }

    /// Sends `batch`, retrying until the server takes it or rejects it; health readings
    /// (`health`) are also dropped on 403, logged once until the server takes them again.
    /// Returns `false` if stopped first: the server may or may not have it.
    fn post(&mut self, batch: Vec<Reading>, health: bool) -> bool {
        let mut backoff = Duration::from_secs(1);
        while !batch.is_empty() {
            match self.client.send(&batch) {
                Ok(()) => {
                    self.counts.sent.fetch_add(batch.len() as u64, Relaxed);
                    (self.counts.last_sent).store(crate::health::now_ms(), Relaxed);
                    if health && self.health_refused {
                        eprintln!("the server takes health readings again");
                        self.health_refused = false;
                    }
                    break;
                }
                Err(Error::Rejected(e)) => {
                    eprintln!("server rejected a batch of {} readings: {e}", batch.len());
                    self.counts.rejected.fetch_add(batch.len() as u64, Relaxed);
                    self.read_at = None; // A tag may have gone: read the catalog again.
                    break;
                }
                Err(e @ Error::Forbidden(_)) if health => {
                    if !self.health_refused {
                        eprintln!(
                            "sending health readings {e}: dropping them until the server takes \
                             them (the token must cover {ROOT}, or the health tags be removed)"
                        );
                        self.health_refused = true;
                    }
                    self.counts.rejected.fetch_add(batch.len() as u64, Relaxed);
                    break;
                }
                Err(e) => {
                    eprintln!("sending to the server {e}; retrying in {backoff:?}");
                    if !self.pause(&mut backoff) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Defines the health tags in `batch` that are not in the catalog, until the server
    /// refuses one: then logs why, once, and defines no more.
    fn define_health(&mut self, batch: &[Reading]) {
        for r in batch {
            if !r.tag.starts_with(ROOT) || self.catalog.contains(&r.tag) {
                continue;
            }
            match self.client.define(&r.tag) {
                Ok(()) => {
                    self.catalog.insert(r.tag.clone());
                }
                Err(e) => {
                    eprintln!(
                        "defining the health tag {:?} {e}: health tags not in the catalog are \
                         skipped (define them with an admin token, or give the connector one)",
                        r.tag
                    );
                    self.may_define = false;
                    return;
                }
            }
        }
    }

    /// Reads the catalog, retrying until the server answers. Returns `false` if stopped first.
    fn read_catalog(&mut self) -> bool {
        let mut backoff = Duration::from_secs(1);
        loop {
            match self.client.tags() {
                Ok((tags, unit)) => {
                    if unit != self.unit {
                        eprintln!("sending times in {unit:?}, the server's unit");
                        self.unit = unit;
                    }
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
