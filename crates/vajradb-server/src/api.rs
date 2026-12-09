//! The HTTP/JSON API: routes, handlers and their errors. The endpoints are described in the
//! user guide (docs/user/server.md).

use std::error::Error;
use std::sync::Arc;

use axum::Extension;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use vajradb::archive::Archive;
use vajradb::catalog::{Codec, Settings, Unit};
use vajradb::codec::Point;
use vajradb::file::Format;
use vajradb::query::{self, Series};
use vajradb::snapshot::{Quality, Snapshot};

use crate::Db;
use crate::auth::{self, Tags, Tokens};

/// Most values one query may return.
pub(crate) const MAX_VALUES: i64 = 1_000_000;

/// The API's routes, serving `db`, and MCP at `/mcp` (see [`crate::mcp::service`] for
/// `local`); with `tokens`, every request needs a bearer token whose role allows it.
pub fn router(db: Arc<Db>, tokens: Option<Arc<Tokens>>, local: bool) -> Router {
    let router = Router::new()
        .route_service("/mcp", crate::mcp::service(db.clone(), local))
        .route("/tags", get(tags).put(set_tag).delete(delete_tag))
        .route("/points", post(write))
        .route("/snapshot", get(current))
        .route("/recorded", get(recorded))
        .route("/interpolated", get(interpolated))
        .route("/plot", get(plot))
        .route("/time-weighted", get(time_weighted))
        .route("/server", get(server))
        .with_state(db);
    match tokens {
        Some(t) => router.layer(axum::middleware::from_fn_with_state(t, auth::check)),
        None => router,
    }
}

/// An error answer: its status and a message.
pub(crate) struct ApiError(StatusCode, pub(crate) String);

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

pub(crate) fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, message.into())
}

fn forbidden(message: String) -> ApiError {
    ApiError(StatusCode::FORBIDDEN, message)
}

pub(crate) type Answer<T> = Result<T, ApiError>;

/// Runs `f` on a thread that may block (on disk I/O or the lock), not on the async runtime.
async fn blocking<T: Send + 'static>(
    db: Arc<Db>,
    f: impl FnOnce(&Db) -> Answer<T> + Send + 'static,
) -> Answer<T> {
    tokio::task::spawn_blocking(move || f(&db))
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}

/// A tag and its settings, as `PUT /tags` takes them and `GET /tags` gives them.
#[derive(Deserialize, Serialize)]
pub(crate) struct TagSettings {
    pub(crate) tag: String,
    pub(crate) codec: String,
    #[serde(default)]
    pub(crate) dev: f64,
    #[serde(default)]
    pub(crate) step: f64,
    #[serde(default)]
    pub(crate) max_gap: i64,
}

/// The header of `GET /tags` naming the unit of the server's timestamps (`s`, `ms`, `us` or
/// `ns`); a server without it is older, and in milliseconds.
const UNIT_HEADER: &str = "vajradb-time-unit";

async fn tags(State(db): State<Arc<Db>>) -> impl IntoResponse {
    let catalog = db.catalog.read().unwrap();
    let unit = [(UNIT_HEADER, catalog.unit().name())];
    let tags = Json(
        catalog
            .tags()
            .map(|(tag, s)| TagSettings {
                tag: tag.to_string(),
                codec: s.codec.name().to_string(),
                dev: s.dev,
                step: s.step,
                max_gap: s.max_gap,
            })
            .collect::<Vec<_>>(),
    );
    (unit, tags)
}

/// The token's [`Tags`], which the token middleware put on the request; every tag without
/// tokens.
type Limit = Option<Extension<Tags>>;

async fn set_tag(
    State(db): State<Arc<Db>>,
    limit: Limit,
    Json(t): Json<TagSettings>,
) -> Answer<StatusCode> {
    let tags = limit.map(|e| e.0).unwrap_or_default();
    blocking(db, move |db| {
        define(db, &tags, &t)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Defines `t.tag` or changes its settings, on disk before it returns; an error (and nothing
/// changed) for a tag outside `tags` (403), an unknown codec or settings the catalog refuses.
/// Blocks on disk I/O.
pub(crate) fn define(db: &Db, tags: &Tags, t: &TagSettings) -> Answer<()> {
    (tags.check(std::iter::once(t.tag.as_str()))).map_err(forbidden)?;
    let codec =
        Codec::from_name(&t.codec).ok_or_else(|| bad_request(format!("no codec {:?}", t.codec)))?;
    let settings = Settings {
        codec,
        dev: t.dev,
        step: t.step,
        max_gap: t.max_gap,
    };
    db.catalog.write().unwrap().set(&t.tag, settings)?;
    Ok(())
}

async fn delete_tag(
    State(db): State<Arc<Db>>,
    limit: Limit,
    Query(q): Query<TagQuery>,
) -> Answer<StatusCode> {
    let tags = limit.map(|e| e.0).unwrap_or_default();
    blocking(db, move |db| {
        delete(db, &tags, &q.tag)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Deletes `tag`: it leaves the catalog, its history is hidden from every query, and its
/// current value and unsealed points are dropped, on disk before it returns. An error for a
/// tag outside `tags` (403) or not in the catalog (404). Blocks on disk I/O and the store's
/// lock, and seals.
pub(crate) fn delete(db: &Db, tags: &Tags, tag: &str) -> Answer<()> {
    tags.check(std::iter::once(tag)).map_err(forbidden)?;
    match db.delete(tag) {
        Ok(true) => Ok(()),
        Ok(false) => Err(ApiError(StatusCode::NOT_FOUND, format!("no tag {tag:?}"))),
        Err(e) => Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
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
async fn write(
    State(db): State<Arc<Db>>,
    limit: Limit,
    Json(points): Json<Vec<In>>,
) -> Answer<StatusCode> {
    let tags = limit.map(|e| e.0).unwrap_or_default();
    blocking(db, move |db| {
        let points: Vec<_> = points
            .iter()
            .map(|p| (p.tag.as_str(), (p.t, p.v), p.q))
            .collect();
        write_points(db, &tags, &points)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Writes readings and returns once they are on disk; writes none if any is invalid (see
/// `Snapshot::write`) or for a tag outside `tags` (403). Blocks on disk I/O and the store's
/// lock.
pub(crate) fn write_points(db: &Db, tags: &Tags, points: &[(&str, Point, Quality)]) -> Answer<()> {
    tags.check(points.iter().map(|p| p.0)).map_err(forbidden)?;
    db.store.lock().unwrap().snapshot.write(points)?;
    Ok(())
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
    limit: Option<i64>,
}

/// `tag`'s history around `start..=end` (see [`Series::of`]); 404 if the catalog doesn't
/// have it.
pub(crate) fn series(db: &Db, tag: &str, start: i64, end: i64) -> Answer<Series> {
    read(db, tag, |a, s, codec| {
        Series::of(a, s, tag, codec, start, end)
    })
}

/// [`query::plot`] of `tag`: answered from the archive's summaries where they can be, so the
/// HTTP API, SQL and MCP give the same answers.
pub(crate) fn plot_of(
    db: &Db,
    tag: &str,
    start: i64,
    end: i64,
    intervals: usize,
) -> Answer<Vec<(Point, Quality)>> {
    read(db, tag, |a, s, codec| {
        query::plot(a, s, tag, codec, start, end, intervals)
    })
}

/// [`query::time_weighted`] of `tag`, as [`plot_of`]: the integral and the duration it covers.
pub(crate) fn time_weighted_of(db: &Db, tag: &str, start: i64, end: i64) -> Answer<(f64, i64)> {
    read(db, tag, |a, s, codec| {
        query::time_weighted(a, s, tag, codec, start, end)
    })
}

/// `read` on the archive, the snapshot and `tag`'s codec; 404 if the catalog doesn't have it.
fn read<T>(
    db: &Db,
    tag: &str,
    read: impl FnOnce(&Archive, &Snapshot, Codec) -> vajradb::file::Result<T>,
) -> Answer<T> {
    let settings = db.catalog.read().unwrap().get(tag);
    let settings =
        settings.ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no tag {tag:?}")))?;
    let store = db.store.lock().unwrap();
    read(&store.archive, &store.snapshot, settings.codec)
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

/// A page of recorded points, and where the next page starts: `null` once the range is done.
#[derive(Serialize)]
struct Page {
    points: Vec<Out>,
    next: Option<i64>,
}

/// The stored points in the range; with `limit`, at most that many as a [`Page`].
async fn recorded(State(db): State<Arc<Db>>, Query(q): Query<RangeQuery>) -> Answer<Response> {
    let limit = match q.limit {
        None => None,
        Some(n @ 1..=MAX_VALUES) => Some(n as usize),
        Some(_) => return Err(bad_request(format!("limit must be from 1 to {MAX_VALUES}"))),
    };
    blocking(db, move |db| {
        let Some(limit) = limit else {
            let s = series(db, &q.tag, q.start, q.end)?;
            let points: Vec<Out> = s
                .recorded(q.start, q.end)
                .into_iter()
                .map(Out::stored)
                .collect();
            return Ok(Json(points).into_response());
        };
        let (points, next) = page(db, &q.tag, q.start, q.end, limit)?;
        let points = points.into_iter().map(Out::stored).collect();
        Ok(Json(Page { points, next }).into_response())
    })
    .await
}

/// Stored points with their quality.
pub(crate) type Points = Vec<(Point, Quality)>;

/// At most `limit` of `tag`'s stored points in `start..=end`, and the time of the next one
/// (where the next page starts), if there is one in the range.
pub(crate) fn page(
    db: &Db,
    tag: &str,
    start: i64,
    end: i64,
    limit: usize,
) -> Answer<(Points, Option<i64>)> {
    // Read only as far as the archive's blocks hold one point more than the page.
    let enough = db
        .store
        .lock()
        .unwrap()
        .archive
        .end_for(tag, start, limit + 1);
    let end = enough.map_or(end, |t| t.min(end));
    let mut points = series(db, tag, start, end)?.recorded(start, end);
    let next = points.get(limit).map(|p| p.0.0);
    points.truncate(limit);
    Ok((points, next))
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
        let s = series(db, &q.tag, q.start, q.end)?;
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
        let (start, end) = (q.start, q.end);
        let plot = plot_of(db, &q.tag, start, end, intervals as usize)?;
        Ok(Json(plot.into_iter().map(Out::stored).collect()))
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
        let (integral, duration) = time_weighted_of(db, &q.tag, q.start, q.end)?;
        Ok(Json(TimeWeighted {
            average: (duration > 0).then(|| integral / duration as f64),
            integral,
            duration,
        }))
    })
    .await
}

/// How the server runs, as `GET /server` and MCP's `server` tool answer it: no secrets and no
/// paths.
#[derive(Serialize)]
pub(crate) struct Server {
    version: &'static str,
    /// The data directory's time unit.
    unit: &'static str,
    /// `--seal-every`, in seconds.
    seal_every: u64,
    /// `--format`: the file format of new archive files.
    format: &'static str,
    /// The address Flight SQL listens on, or null when it is off.
    flight: Option<String>,
    tls: bool,
    /// Whether every request needs a token.
    tokens: bool,
    /// The data directory's size in bytes, every file in it counted.
    bytes: u64,
    /// Archive files: data files, late files and summary files (of both).
    data_files: u64,
    late_files: u64,
    summary_files: u64,
    /// When the last seal since the server started ended, in the data directory's unit
    /// since the Unix epoch; null before the first.
    last_seal: Option<i64>,
}

async fn server(State(db): State<Arc<Db>>) -> Answer<Json<Server>> {
    blocking(db, |db| Ok(Json(server_of(db)?))).await
}

/// How the server runs; the directory is walked for its size and files. Blocks on disk I/O.
pub(crate) fn server_of(db: &Db) -> Answer<Server> {
    let r = &db.running;
    let unit = db.catalog.read().unwrap().unit();
    let last_seal = r.last_seal.lock().unwrap().map(|t| {
        let d = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let n = match unit {
            Unit::Seconds => d.as_secs() as u128,
            Unit::Milliseconds => d.as_millis(),
            Unit::Microseconds => d.as_micros(),
            Unit::Nanoseconds => d.as_nanos(),
        };
        n as i64
    });
    let mut s = Server {
        version: env!("CARGO_PKG_VERSION"),
        unit: unit.name(),
        seal_every: r.seal_every.as_secs(),
        format: r.format.extension(),
        flight: r.flight.get().map(|a| a.to_string()),
        tls: r.tls,
        tokens: r.tokens,
        bytes: 0,
        data_files: 0,
        late_files: 0,
        summary_files: 0,
        last_seal,
    };
    let io = |e: std::io::Error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    s.bytes = size(&r.dir).map_err(io)?;
    // ponytail: counted by name (see the archive module's file names), not from the
    // archive's index, so a query never waits on the store's lock for it.
    for e in std::fs::read_dir(r.dir.join("archive"))
        .map_err(io)?
        .flatten()
    {
        let name = e.file_name();
        let name = name.to_string_lossy();
        let Some((stem, ext)) = name.rsplit_once('.') else {
            continue;
        };
        if !Format::ALL.iter().any(|f| f.extension() == ext) {
            continue; // the compaction journal, a file being written
        }
        if stem.ends_with(".summary") {
            s.summary_files += 1;
        } else if stem.ends_with(".late") {
            s.late_files += 1;
        } else {
            s.data_files += 1;
        }
    }
    Ok(s)
}

/// The bytes of every file under `dir`. A file removed while it is walked (by a compaction)
/// is skipped.
fn size(dir: &std::path::Path) -> std::io::Result<u64> {
    let mut bytes = 0;
    for e in std::fs::read_dir(dir)?.flatten() {
        match e.file_type() {
            Ok(t) if t.is_dir() => bytes += size(&e.path()).unwrap_or(0),
            _ => bytes += e.metadata().map_or(0, |m| m.len()),
        }
    }
    Ok(bytes)
}
