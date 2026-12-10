//! The server's metrics, for `GET /metrics` in the Prometheus text format (0.0.4), written by
//! hand: counters and histograms of atomics updated where things happen (writes, seals,
//! compactions, requests), gauges set when what they measure changes, and the process and
//! the volume read at each scrape. The metrics are listed in the user guide
//! (docs/user/server.md, Monitoring).
//!
//! A scrape takes no lock the writes or queries take but the catalog's read lock, and does not
//! walk the data directory: it reads atomics, the archive's file listing kept since its last
//! change, a few files under `/proc/self` and one `statvfs`, in well under a millisecond.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use axum::extract::{MatchedPath, Request, State};
use axum::http::{Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use vajradb::archive;

use crate::Db;

/// Upper bounds of every histogram's buckets, in seconds; `+Inf` follows.
const BUCKETS: [f64; 14] = [
    0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// A histogram of durations: a count per bucket (not cumulative; the last is `+Inf`) and the
/// sum, in nanoseconds.
#[derive(Default)]
pub(crate) struct Histogram {
    counts: [AtomicU64; BUCKETS.len() + 1],
    nanos: AtomicU64,
}

impl Histogram {
    pub(crate) fn observe(&self, d: Duration) {
        let secs = d.as_secs_f64();
        let i = BUCKETS.partition_point(|&b| b < secs);
        self.counts[i].fetch_add(1, Relaxed);
        self.nanos.fetch_add(d.as_nanos() as u64, Relaxed);
    }

    /// The cumulative bucket counts (the last is `+Inf`, also the count) and the sum in
    /// seconds. Each bucket is read once, so the buckets and the count always agree.
    fn read(&self) -> ([u64; BUCKETS.len() + 1], f64) {
        let mut out = [0; BUCKETS.len() + 1];
        let mut total = 0;
        for (o, c) in out.iter_mut().zip(&self.counts) {
            total += c.load(Relaxed);
            *o = total;
        }
        (out, self.nanos.load(Relaxed) as f64 / 1e9)
    }
}

/// Histograms by label values, made on first use.
// ponytail: one mutex per family, taken once per request; per-label atomics found without a
// lock if a busy server shows contention here.
#[derive(Default)]
pub(crate) struct Labelled(Mutex<BTreeMap<Vec<String>, Arc<Histogram>>>);

impl Labelled {
    pub(crate) fn observe(&self, labels: Vec<String>, d: Duration) {
        let h = self.0.lock().unwrap().entry(labels).or_default().clone();
        h.observe(d);
    }
}

/// Seals or compactions: their time, failures, the files and bytes they wrote to the archive,
/// and when the last one ended.
#[derive(Default)]
pub(crate) struct Runs {
    time: Histogram,
    failed: AtomicU64,
    files: AtomicU64,
    bytes: AtomicU64,
    /// Milliseconds since the Unix epoch; 0 before the first.
    last: AtomicU64,
}

/// Every metric the server keeps itself.
#[derive(Default)]
pub(crate) struct Metrics {
    /// Write requests and their points, accepted (0) and refused (1).
    requests: [AtomicU64; 2],
    points: [AtomicU64; 2],
    /// Appending a batch to the write-ahead log and syncing it.
    wal: Histogram,
    /// Labels: route, method, status class.
    http: Labelled,
    /// Labels: method, gRPC status.
    flight: Labelled,
    /// Labels: tool, outcome.
    mcp: Labelled,
    seals: Runs,
    compactions: Runs,
    snapshot_tags: AtomicU64,
    unsealed: AtomicU64,
    summary_bytes: AtomicU64,
    /// As of the last scrape that found the store's lock free.
    stale_tags: AtomicU64,
    /// The archive's own files and their sizes, as of its last change.
    files: Mutex<HashMap<String, u64>>,
}

impl Metrics {
    /// Counts a write request of `points` points, accepted or not, that took `wal` in the log
    /// (`None` if it was refused before).
    pub(crate) fn write(&self, points: usize, accepted: bool, wal: Option<Duration>) {
        let i = usize::from(!accepted);
        self.requests[i].fetch_add(1, Relaxed);
        self.points[i].fetch_add(points as u64, Relaxed);
        if let Some(d) = wal {
            self.wal.observe(d);
        }
    }

    pub(crate) fn mcp(&self, tool: &str, ok: bool, d: Duration) {
        let outcome = if ok { "ok" } else { "error" };
        self.mcp.observe(vec![tool.into(), outcome.into()], d);
    }

    /// Sets the snapshot's and the archive's gauges. Called with the store's lock held, after
    /// anything that changes them; cheap (the summaries are summed only by the archive calls).
    pub(crate) fn store(&self, store: &crate::Store, archive_changed: bool) {
        let s = &store.snapshot;
        self.snapshot_tags.store(s.tag_count() as u64, Relaxed);
        self.unsealed.store(s.unsealed_readings() as u64, Relaxed);
        if archive_changed {
            (self.summary_bytes).store(store.archive.summary_bytes() as u64, Relaxed);
        }
    }

    /// Lists the archive directory `dir` again, adding the files that are new since the last
    /// listing, and their bytes, to `runs` (if any). A file that cannot be listed is left out.
    fn relist(&self, dir: &Path, runs: Option<&Runs>) {
        let now: HashMap<String, u64> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                archive::kind(&name)?;
                Some((name, e.metadata().ok()?.len()))
            })
            .collect();
        let mut files = self.files.lock().unwrap();
        if let Some(r) = runs {
            let new: Vec<u64> = (now.iter())
                .filter(|(f, _)| !files.contains_key(*f))
                .map(|(_, b)| *b)
                .collect();
            r.files.fetch_add(new.len() as u64, Relaxed);
            r.bytes.fetch_add(new.iter().sum(), Relaxed);
        }
        *files = now;
    }

    /// Lists the archive in `dir` as it is when the server opens.
    pub(crate) fn opened(&self, dir: &Path) {
        self.relist(dir, None);
    }

    /// Records a seal (`compaction` false; every seal, one with nothing to seal too) or a
    /// compaction that took `d` and ended with `ok`, in the archive in `dir`.
    pub(crate) fn ran(&self, dir: &Path, compaction: bool, ok: bool, d: Duration) {
        let runs = if compaction {
            &self.compactions
        } else {
            &self.seals
        };
        runs.time.observe(d);
        if !ok {
            runs.failed.fetch_add(1, Relaxed);
        }
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let now = now.unwrap_or_default().as_millis() as u64;
        runs.last.store(now, Relaxed);
        self.relist(dir, Some(runs));
    }
}

/// A metric: its name, help and type, and its samples.
pub(crate) struct Family {
    pub(crate) name: String,
    pub(crate) help: &'static str,
    pub(crate) kind: Kind,
    pub(crate) samples: Vec<Sample>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Kind {
    Counter,
    Gauge,
    Histogram,
}

/// One value of a [`Family`]: the suffix of its name (`_bucket`, `_sum` and `_count` for a
/// histogram, else empty), its labels and the value.
pub(crate) struct Sample {
    pub(crate) suffix: &'static str,
    pub(crate) labels: Vec<(&'static str, String)>,
    pub(crate) value: f64,
}

/// Collects families.
struct Out(Vec<Family>);

impl Out {
    fn family(&mut self, name: impl Into<String>, help: &'static str, kind: Kind) -> &mut Family {
        self.0.push(Family {
            name: name.into(),
            help,
            kind,
            samples: vec![],
        });
        self.0.last_mut().unwrap()
    }

    fn one(&mut self, name: impl Into<String>, help: &'static str, kind: Kind, value: f64) {
        self.family(name, help, kind).samples.push(Sample {
            suffix: "",
            labels: vec![],
            value,
        });
    }

    fn histograms<'a>(
        &mut self,
        name: impl Into<String>,
        help: &'static str,
        all: impl IntoIterator<Item = (Vec<(&'static str, String)>, &'a Histogram)>,
    ) {
        let f = self.family(name, help, Kind::Histogram);
        for (labels, h) in all {
            let (counts, sum) = h.read();
            for (i, &c) in counts.iter().enumerate() {
                let le = BUCKETS.get(i).map_or("+Inf".into(), |b| b.to_string());
                let mut labels = labels.clone();
                labels.push(("le", le));
                f.samples.push(Sample {
                    suffix: "_bucket",
                    labels,
                    value: c as f64,
                });
            }
            let count = counts[BUCKETS.len()] as f64;
            for (suffix, value) in [("_sum", sum), ("_count", count)] {
                (f.samples).push(Sample {
                    suffix,
                    labels: labels.clone(),
                    value,
                });
            }
        }
    }

    fn labelled(&mut self, name: &str, help: &'static str, l: &Labelled, keys: &[&'static str]) {
        let all: Vec<_> = l.0.lock().unwrap().clone().into_iter().collect();
        let all = all.iter().map(|(values, h)| {
            let labels = keys.iter().copied().zip(values.iter().cloned()).collect();
            (labels, &**h)
        });
        self.histograms(name, help, all);
    }

    fn runs(&mut self, what: &str, r: &Runs) {
        let help = |s: &'static str, c: &'static str| if what == "seal" { s } else { c };
        self.histograms(
            format!("vajradb_{what}_duration_seconds"),
            help("Time seals took.", "Time compactions took."),
            [(vec![], &r.time)],
        );
        let counters = [
            (
                "failures_total",
                help("Seals that failed.", "Compactions that failed."),
                &r.failed,
            ),
            (
                "files_written_total",
                help(
                    "Archive files seals wrote (merged files included).",
                    "Archive files compactions wrote.",
                ),
                &r.files,
            ),
            (
                "bytes_written_total",
                help(
                    "Bytes of the archive files seals wrote.",
                    "Bytes of the archive files compactions wrote.",
                ),
                &r.bytes,
            ),
        ];
        for (name, h, c) in counters {
            let v = c.load(Relaxed) as f64;
            self.one(format!("vajradb_{what}_{name}"), h, Kind::Counter, v);
        }
        self.one(
            format!("vajradb_last_{what}_timestamp_seconds"),
            help(
                "When the last seal since the server started ended (Unix time); 0 before.",
                "When the last compaction since the server started ended (Unix time); 0 before.",
            ),
            Kind::Gauge,
            r.last.load(Relaxed) as f64 / 1e3,
        );
    }
}

/// Every metric, as a scrape answers it. Takes the catalog's read lock and reads `/proc/self`
/// and the volume; never waits for the store's lock or reads the data directory. The stale
/// tags are counted only when the store's lock is free, else the last count stands.
pub(crate) fn families(db: &Db) -> Vec<Family> {
    let m = &db.metrics;
    let mut out = Out(vec![]);
    process(&mut out);
    volume(&mut out, &db.running.dir);

    // ponytail: a scrape during a seal reports the count of the scrape before; a count kept
    // up by writes if that proves too coarse.
    if let Ok(store) = db.store.try_lock() {
        let stale = crate::api::stale_in(&store.snapshot, &db.catalog.read().unwrap(), None);
        m.stale_tags.store(stale.len() as u64, Relaxed);
    }
    out.one(
        "vajradb_stale_tags",
        "Tags with a stale_after not updated within it.",
        Kind::Gauge,
        m.stale_tags.load(Relaxed) as f64,
    );

    let tags = db.catalog.read().unwrap().tags().count();
    out.one(
        "vajradb_tags",
        "Tags defined in the catalog.",
        Kind::Gauge,
        tags as f64,
    );
    let gauges = [
        (
            "vajradb_snapshot_tags",
            "Tags with a current value in the snapshot.",
            &m.snapshot_tags,
        ),
        (
            "vajradb_snapshot_unsealed_readings",
            "Readings written since the last seal, late ones included.",
            &m.unsealed,
        ),
        (
            "vajradb_archive_summary_memory_bytes",
            "Estimated memory the archive's summaries take.",
            &m.summary_bytes,
        ),
    ];
    for (name, help, g) in gauges {
        out.one(name, help, Kind::Gauge, g.load(Relaxed) as f64);
    }
    let mut by_kind: BTreeMap<&str, (u64, u64)> =
        [("data", (0, 0)), ("late", (0, 0)), ("summary", (0, 0))].into();
    for (name, bytes) in m.files.lock().unwrap().iter() {
        let k = match archive::kind(name) {
            Some(archive::Kind::Data) => "data",
            Some(archive::Kind::Late) => "late",
            _ => "summary",
        };
        let e = by_kind.get_mut(k).unwrap();
        e.0 += 1;
        e.1 += bytes;
    }
    let f = out.family(
        "vajradb_archive_files",
        "Archive files, by kind: data, late and summary files (of both).",
        Kind::Gauge,
    );
    for (k, (n, _)) in &by_kind {
        f.samples.push(Sample {
            suffix: "",
            labels: vec![("kind", k.to_string())],
            value: *n as f64,
        });
    }
    let f = out.family(
        "vajradb_archive_bytes",
        "Bytes of the archive files, by kind.",
        Kind::Gauge,
    );
    for (k, (_, b)) in &by_kind {
        f.samples.push(Sample {
            suffix: "",
            labels: vec![("kind", k.to_string())],
            value: *b as f64,
        });
    }

    for (name, help, c) in [
        (
            "vajradb_write_requests_total",
            "Write requests (HTTP and MCP), accepted or refused (invalid, not allowed, or failed).",
            &m.requests,
        ),
        (
            "vajradb_write_points_total",
            "Points in write requests, accepted or refused.",
            &m.points,
        ),
    ] {
        let f = out.family(name, help, Kind::Counter);
        for (i, outcome) in ["accepted", "refused"].into_iter().enumerate() {
            f.samples.push(Sample {
                suffix: "",
                labels: vec![("outcome", outcome.into())],
                value: c[i].load(Relaxed) as f64,
            });
        }
    }
    out.histograms(
        "vajradb_wal_write_duration_seconds",
        "Time to append a write's batch to the write-ahead log and sync it to disk.",
        [(vec![], &m.wal)],
    );
    out.runs("seal", &m.seals);
    out.runs("compaction", &m.compactions);
    out.labelled(
        "vajradb_http_request_duration_seconds",
        "HTTP requests by route (unmatched for none), method and status class, and the time \
         to their answer's headers.",
        &m.http,
        &["route", "method", "status"],
    );
    out.labelled(
        "vajradb_flight_request_duration_seconds",
        "Flight SQL calls by method and gRPC status code, and the time until their answer \
         starts.",
        &m.flight,
        &["method", "code"],
    );
    out.labelled(
        "vajradb_mcp_tool_call_duration_seconds",
        "MCP tool calls by tool and outcome (ok, or error: a tool error), and their time.",
        &m.mcp,
        &["tool", "outcome"],
    );
    out.0
}

/// `families` in the Prometheus text format 0.0.4.
pub(crate) fn text(families: &[Family]) -> String {
    let mut s = String::new();
    for f in families {
        let kind = match f.kind {
            Kind::Counter => "counter",
            Kind::Gauge => "gauge",
            Kind::Histogram => "histogram",
        };
        let _ = writeln!(s, "# HELP {} {}", f.name, f.help);
        let _ = writeln!(s, "# TYPE {} {kind}", f.name);
        for x in &f.samples {
            s += &f.name;
            s += x.suffix;
            if !x.labels.is_empty() {
                let labels: Vec<String> = (x.labels.iter())
                    .map(|(k, v)| format!("{k}=\"{}\"", escape(v)))
                    .collect();
                let _ = write!(s, "{{{}}}", labels.join(","));
            }
            let _ = writeln!(s, " {}", x.value);
        }
    }
    s
}

/// A label value escaped as the text format needs: backslash, double quote, line feed.
fn escape(v: &str) -> String {
    v.replace('\\', r"\\")
        .replace('"', "\\\"")
        .replace('\n', r"\n")
}

/// `GET /metrics`.
pub(crate) async fn metrics(State(db): State<Arc<Db>>) -> Response {
    // Reads a few small files: on a thread that may block.
    let body = tokio::task::spawn_blocking(move || text(&families(&db))).await;
    let body = body.unwrap_or_default();
    let kind = "text/plain; version=0.0.4; charset=utf-8";
    ([(header::CONTENT_TYPE, kind)], body).into_response()
}

/// A method as a label: the standard ones by name, any other as `other`, so the labels stay
/// few whatever clients send.
fn method(m: &Method) -> String {
    let known = [
        Method::GET,
        Method::POST,
        Method::PUT,
        Method::DELETE,
        Method::HEAD,
        Method::OPTIONS,
        Method::PATCH,
    ];
    if known.contains(m) {
        m.as_str()
    } else {
        "other"
    }
    .into()
}

/// Middleware timing every HTTP request, by the route it matched.
pub(crate) async fn http(State(db): State<Arc<Db>>, request: Request, next: Next) -> Response {
    let route = (request.extensions().get::<MatchedPath>())
        .map_or("unmatched", |p| p.as_str())
        .to_string();
    let method = method(request.method());
    let started = Instant::now();
    let answer = next.run(request).await;
    let status = format!("{}xx", answer.status().as_u16() / 100);
    (db.metrics.http).observe(vec![route, method, status], started.elapsed());
    answer
}

/// Middleware timing every Flight SQL call, by its gRPC method (`other` for one Flight does not
/// have) and the gRPC status it answered with before its answer started (0 once it streams).
pub(crate) async fn flight(State(db): State<Arc<Db>>, request: Request, next: Next) -> Response {
    const METHODS: [&str; 10] = [
        "Handshake",
        "ListFlights",
        "GetFlightInfo",
        "PollFlightInfo",
        "GetSchema",
        "DoGet",
        "DoPut",
        "DoExchange",
        "DoAction",
        "ListActions",
    ];
    let path = request.uri().path();
    let method = (path.strip_prefix("/arrow.flight.protocol.FlightService/"))
        .filter(|m| METHODS.contains(m))
        .unwrap_or("other")
        .to_string();
    let started = Instant::now();
    let answer = next.run(request).await;
    let code = (answer.headers().get("grpc-status"))
        .and_then(|v| v.to_str().ok()?.parse::<u8>().ok())
        .unwrap_or(0)
        .to_string();
    (db.metrics.flight).observe(vec![method, code], started.elapsed());
    answer
}

/// The standard process metrics, from `/proc/self`; left out if it cannot be read.
#[cfg(target_os = "linux")]
fn process(out: &mut Out) {
    let read = |p: &str| std::fs::read_to_string(p).ok();
    // The fields after the command, which is in parentheses and may hold anything: the 3rd
    // field of proc(5)'s list is at 0.
    let Some(stat) = read("/proc/self/stat") else {
        return;
    };
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return;
    };
    let f: Vec<f64> = (rest.split_whitespace())
        .map(|x| x.parse().unwrap_or(f64::NAN))
        .collect();
    let field = |n: usize| f.get(n - 3).copied().unwrap_or(f64::NAN);
    let ticks = rustix::param::clock_ticks_per_second() as f64;
    let page = rustix::param::page_size() as f64;
    let boot = read("/proc/stat").and_then(|s| {
        let line = s.lines().find(|l| l.starts_with("btime "))?;
        line[6..].trim().parse::<f64>().ok()
    });
    out.one(
        "process_cpu_seconds_total",
        "Total user and system CPU time spent in seconds.",
        Kind::Counter,
        (field(14) + field(15)) / ticks,
    );
    out.one(
        "process_resident_memory_bytes",
        "Resident memory size in bytes.",
        Kind::Gauge,
        field(24) * page,
    );
    out.one(
        "process_virtual_memory_bytes",
        "Virtual memory size in bytes.",
        Kind::Gauge,
        field(23),
    );
    out.one(
        "process_threads",
        "Number of OS threads in the process.",
        Kind::Gauge,
        field(20),
    );
    if let Some(boot) = boot {
        out.one(
            "process_start_time_seconds",
            "Start time of the process since unix epoch in seconds.",
            Kind::Gauge,
            boot + field(22) / ticks,
        );
    }
    if let Ok(fds) = std::fs::read_dir("/proc/self/fd") {
        out.one(
            "process_open_fds",
            "Number of open file descriptors.",
            Kind::Gauge,
            fds.count() as f64,
        );
    }
    let max = read("/proc/self/limits").and_then(|s| {
        let line = s.lines().find(|l| l.starts_with("Max open files"))?;
        line.split_whitespace().nth(3)?.parse::<f64>().ok()
    });
    if let Some(max) = max {
        out.one(
            "process_max_fds",
            "Maximum number of open file descriptors.",
            Kind::Gauge,
            max,
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn process(_: &mut Out) {}

/// The free and total bytes of the volume holding `dir`; left out if it cannot be read.
#[cfg(unix)]
fn volume(out: &mut Out, dir: &Path) {
    let Ok(v) = rustix::fs::statvfs(dir) else {
        return;
    };
    out.one(
        "vajradb_volume_free_bytes",
        "Bytes free on the data directory's volume, for the server's user.",
        Kind::Gauge,
        (v.f_bavail * v.f_frsize) as f64,
    );
    out.one(
        "vajradb_volume_size_bytes",
        "Size of the data directory's volume in bytes.",
        Kind::Gauge,
        (v.f_blocks * v.f_frsize) as f64,
    );
}

#[cfg(not(unix))]
fn volume(_: &mut Out, _: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histograms_are_cumulative_and_count_every_observation() {
        let h = Histogram::default();
        for ms in [0, 1, 7, 7, 300, 20_000] {
            h.observe(Duration::from_millis(ms));
        }
        let (counts, sum) = h.read();
        assert!(counts.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(counts[BUCKETS.len()], 6);
        assert_eq!(counts[0], 1); // 0 ms
        assert_eq!(counts[1], 2); // and 1 ms: a bound is inclusive
        assert!((sum - 20.315).abs() < 1e-9);
    }

    #[test]
    fn text_escapes_labels() {
        let f = Family {
            name: "x".into(),
            help: "h",
            kind: Kind::Gauge,
            samples: vec![Sample {
                suffix: "",
                labels: vec![("a", "q\"\\\n".into())],
                value: 1.5,
            }],
        };
        assert_eq!(
            text(&[f]),
            "# HELP x h\n# TYPE x gauge\nx{a=\"q\\\"\\\\\\n\"} 1.5\n"
        );
    }
}
