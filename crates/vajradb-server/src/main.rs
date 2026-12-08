//! `vajradb-server`: the historian. It takes points over HTTP, logs them in the snapshot's
//! write-ahead log before acknowledging them, seals them into the archive periodically and on
//! shutdown, and answers the historian queries over HTTP/JSON.
//!
//! Usage: `vajradb-server [--dir DIR] [--listen ADDR] [--seal-every SECONDS] [--format F]`.
//! The endpoints are described in the user guide (docs/user/server.md).

use std::error::Error;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use vajradb::archive::Archive;
use vajradb::catalog::{Catalog, Codec, Settings};
use vajradb::codec::Point;
use vajradb::file::Format;
use vajradb::query::Series;
use vajradb::snapshot::{Quality, Snapshot};

const USAGE: &str = "usage: vajradb-server [--dir DIR] [--listen ADDR] [--seal-every SECONDS] \
[--format vortex|parquet]
  --dir         data directory (default: data)
  --listen      address to serve HTTP on (default: 127.0.0.1:8650)
  --seal-every  seconds between seals (default: 600)
  --format      file format for new archive files (default: vortex)";

/// Most values one query may return.
const MAX_VALUES: i64 = 1_000_000;

struct Config {
    dir: PathBuf,
    listen: String,
    seal_every: Duration,
    format: Format,
}

fn config() -> Result<Config, String> {
    let mut c = Config {
        dir: "data".into(),
        listen: "127.0.0.1:8650".into(),
        seal_every: Duration::from_secs(600),
        format: Format::Vortex,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--dir" => c.dir = value()?.into(),
            "--listen" => c.listen = value()?,
            "--seal-every" => {
                let secs: u64 = value()?.parse().map_err(|e| format!("--seal-every: {e}"))?;
                c.seal_every = Duration::from_secs(secs.max(1));
            }
            "--format" => {
                let f = value()?;
                c.format = Format::ALL
                    .into_iter()
                    .find(|x| x.extension() == f)
                    .ok_or(format!("--format: no format {f:?}"))?;
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            _ => return Err(format!("unknown argument {arg:?}\n{USAGE}")),
        }
    }
    Ok(c)
}

/// The historian's subsystems. The catalog has its own lock because the snapshot looks
/// settings up in it while writing.
struct Db {
    catalog: Arc<RwLock<Catalog>>,
    // ponytail: one lock over snapshot and archive, so a long query holds up writes; split
    // it (queries read the archive's immutable files without it) when that shows.
    store: Mutex<Store>,
}

struct Store {
    snapshot: Snapshot,
    archive: Archive,
}

impl Db {
    fn seal(&self) -> vajradb::file::Result<()> {
        let Store { snapshot, archive } = &mut *self.store.lock().unwrap();
        snapshot.seal(|blocks| archive.write(blocks))
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let config = match config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("vajradb-server: {e}");
            return ExitCode::from(2);
        }
    };
    match serve(config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vajradb-server: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn serve(c: Config) -> Result<(), Box<dyn Error + Send + Sync>> {
    let catalog = Arc::new(RwLock::new(Catalog::open(&c.dir)?));
    let lookup = catalog.clone();
    let snapshot = Snapshot::open(&c.dir.join("snapshot"), move |tag| {
        lookup.read().unwrap().get(tag)
    })?;
    let archive = Archive::open(&c.dir.join("archive"), c.format)?;
    let mut snapshot = snapshot;
    for (tag, _) in catalog.read().unwrap().tags() {
        if let Some(last) = archive.summaries(tag).last() {
            snapshot.resume(tag, last.last)?;
        }
    }
    let db = Arc::new(Db {
        catalog,
        store: Mutex::new(Store { snapshot, archive }),
    });

    let sealer = db.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(c.seal_every);
        tick.tick().await; // the first tick is immediate
        loop {
            tick.tick().await;
            let db = sealer.clone();
            match tokio::task::spawn_blocking(move || db.seal()).await {
                Ok(Ok(())) => {}
                // The points stay in the log, and the next seal tries again.
                Ok(Err(e)) => eprintln!("vajradb-server: seal failed: {e}"),
                Err(e) => eprintln!("vajradb-server: seal failed: {e}"),
            }
        }
    });

    let app = Router::new()
        .route("/tags", get(tags).put(set_tag))
        .route("/points", post(write))
        .route("/snapshot", get(current))
        .route("/recorded", get(recorded))
        .route("/interpolated", get(interpolated))
        .route("/plot", get(plot))
        .route("/time-weighted", get(time_weighted))
        .with_state(db.clone());
    let listener = tokio::net::TcpListener::bind(&c.listen).await?;
    println!("listening on {}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await?;
    let sealer = db.clone();
    tokio::task::spawn_blocking(move || sealer.seal()).await??;
    Ok(())
}

/// Resolves on Ctrl-C, or SIGTERM (how systemd stops a service).
async fn shutdown() {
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
}

/// An error answer: its status and a message.
struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

/// A rejected write is the client's mistake, unless the disk failed.
impl From<Box<dyn Error + Send + Sync>> for ApiError {
    fn from(e: Box<dyn Error + Send + Sync>) -> Self {
        let status = if e.is::<std::io::Error>() {
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::BAD_REQUEST
        };
        ApiError(status, e.to_string())
    }
}

fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, message.into())
}

type Answer<T> = Result<T, ApiError>;

/// Runs `f` on a thread that may block (on disk I/O or the lock), not on the async runtime.
async fn blocking<T: Send + 'static>(
    db: Arc<Db>,
    f: impl FnOnce(&Db) -> Answer<T> + Send + 'static,
) -> Answer<T> {
    tokio::task::spawn_blocking(move || f(&db))
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}

#[derive(Deserialize, Serialize)]
struct TagSettings {
    tag: String,
    codec: String,
    #[serde(default)]
    dev: f64,
    #[serde(default)]
    step: f64,
}

async fn tags(State(db): State<Arc<Db>>) -> Json<Vec<TagSettings>> {
    let catalog = db.catalog.read().unwrap();
    Json(
        catalog
            .tags()
            .map(|(tag, s)| TagSettings {
                tag: tag.to_string(),
                codec: s.codec.name().to_string(),
                dev: s.dev,
                step: s.step,
            })
            .collect(),
    )
}

async fn set_tag(State(db): State<Arc<Db>>, Json(t): Json<TagSettings>) -> Answer<StatusCode> {
    let codec =
        Codec::from_name(&t.codec).ok_or_else(|| bad_request(format!("no codec {:?}", t.codec)))?;
    let settings = Settings {
        codec,
        dev: t.dev,
        step: t.step,
    };
    blocking(db, move |db| {
        db.catalog.write().unwrap().set(&t.tag, settings)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
struct In {
    tag: String,
    t: i64,
    v: f64,
    #[serde(default)]
    q: Quality,
}

/// Answers once every point is on disk; rejects the whole batch if any point is invalid.
async fn write(State(db): State<Arc<Db>>, Json(points): Json<Vec<In>>) -> Answer<StatusCode> {
    blocking(db, move |db| {
        let points: Vec<_> = points
            .iter()
            .map(|p| (p.tag.as_str(), (p.t, p.v), p.q))
            .collect();
        db.store.lock().unwrap().snapshot.write(&points)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// A point in an answer. `v` is null where there is no value: in a Bad interval, or
/// outside the stored points (where `q` is null too).
#[derive(Serialize)]
struct Out {
    t: i64,
    v: Option<f64>,
    q: Option<Quality>,
}

impl Out {
    fn stored(((t, v), q): (Point, Quality)) -> Out {
        Out {
            t,
            v: Some(v),
            q: Some(q),
        }
    }
}

#[derive(Deserialize)]
struct TagQuery {
    tag: String,
}

#[derive(Deserialize)]
struct RangeQuery {
    tag: String,
    start: i64,
    end: i64,
    interval: Option<i64>,
    intervals: Option<i64>,
}

/// `tag`'s history; 404 if the catalog doesn't have it.
fn series(db: &Db, tag: &str) -> Answer<Series> {
    let settings = db.catalog.read().unwrap().get(tag);
    let settings =
        settings.ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no tag {tag:?}")))?;
    let store = db.store.lock().unwrap();
    Series::of(
        &store.archive,
        &store.snapshot,
        tag,
        settings.codec == Codec::Deadband,
    )
    .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn current(State(db): State<Arc<Db>>, Query(q): Query<TagQuery>) -> Answer<Json<Out>> {
    blocking(db, move |db| {
        let current = db.store.lock().unwrap().snapshot.current(&q.tag);
        let current = current
            .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no value for {:?}", q.tag)))?;
        Ok(Json(Out::stored(current)))
    })
    .await
}

async fn recorded(
    State(db): State<Arc<Db>>,
    Query(q): Query<RangeQuery>,
) -> Answer<Json<Vec<Out>>> {
    blocking(db, move |db| {
        let s = series(db, &q.tag)?;
        Ok(Json(
            s.recorded(q.start, q.end)
                .into_iter()
                .map(Out::stored)
                .collect(),
        ))
    })
    .await
}

async fn interpolated(
    State(db): State<Arc<Db>>,
    Query(q): Query<RangeQuery>,
) -> Answer<Json<Vec<Out>>> {
    let interval = q
        .interval
        .filter(|&i| i > 0)
        .ok_or_else(|| bad_request("interval must be a positive number"))?;
    if q.end < q.start || (q.end as i128 - q.start as i128) / interval as i128 >= MAX_VALUES as i128
    {
        return Err(bad_request(format!(
            "need start <= end and at most {MAX_VALUES} values"
        )));
    }
    blocking(db, move |db| {
        let s = series(db, &q.tag)?;
        let values = s.interpolated(q.start, q.end, interval);
        Ok(Json(
            values
                .into_iter()
                .map(|(t, at)| Out {
                    t,
                    v: at.and_then(|a| a.0),
                    q: at.map(|a| a.1),
                })
                .collect(),
        ))
    })
    .await
}

async fn plot(State(db): State<Arc<Db>>, Query(q): Query<RangeQuery>) -> Answer<Json<Vec<Out>>> {
    let intervals = q
        .intervals
        .filter(|i| (1..=MAX_VALUES / 4).contains(i))
        .ok_or_else(|| bad_request(format!("intervals must be from 1 to {}", MAX_VALUES / 4)))?;
    blocking(db, move |db| {
        let s = series(db, &q.tag)?;
        Ok(Json(
            s.plot(q.start, q.end, intervals as usize)
                .into_iter()
                .map(Out::stored)
                .collect(),
        ))
    })
    .await
}

/// The time-weighted integral (value × time unit), the time it covers, and their quotient,
/// the average (null if no time is covered).
#[derive(Serialize)]
struct TimeWeighted {
    average: Option<f64>,
    integral: f64,
    duration: i64,
}

async fn time_weighted(
    State(db): State<Arc<Db>>,
    Query(q): Query<RangeQuery>,
) -> Answer<Json<TimeWeighted>> {
    blocking(db, move |db| {
        let (integral, duration) = series(db, &q.tag)?.time_weighted(q.start, q.end);
        Ok(Json(TimeWeighted {
            average: (duration > 0).then(|| integral / duration as f64),
            integral,
            duration,
        }))
    })
    .await
}
