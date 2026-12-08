//! The HTTP/JSON API: routes, handlers and their errors. The endpoints are described in the
//! user guide (docs/user/server.md).

use std::error::Error;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use vajradb::archive::Archive;
use vajradb::catalog::{Codec, Settings};
use vajradb::codec::Point;
use vajradb::query::{self, Series};
use vajradb::snapshot::{Quality, Snapshot};

use crate::Db;
use crate::auth::{self, Tokens};

/// Most values one query may return.
pub(crate) const MAX_VALUES: i64 = 1_000_000;

/// The API's routes, serving `db`, and MCP at `/mcp` (see [`crate::mcp::service`] for
/// `local`); with `tokens`, every request needs a bearer token whose role allows it.
pub fn router(db: Arc<Db>, tokens: Option<Arc<Tokens>>, local: bool) -> Router {
    let router = Router::new()
        .route_service("/mcp", crate::mcp::service(db.clone(), local))
        .route("/tags", get(tags).put(set_tag))
        .route("/points", post(write))
        .route("/snapshot", get(current))
        .route("/recorded", get(recorded))
        .route("/interpolated", get(interpolated))
        .route("/plot", get(plot))
        .route("/time-weighted", get(time_weighted))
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

async fn set_tag(State(db): State<Arc<Db>>, Json(t): Json<TagSettings>) -> Answer<StatusCode> {
    blocking(db, move |db| {
        define(db, &t)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Defines `t.tag` or changes its settings, on disk before it returns; an error (and nothing
/// changed) for an unknown codec or settings the catalog refuses. Blocks on disk I/O.
pub(crate) fn define(db: &Db, t: &TagSettings) -> Answer<()> {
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
        write_points(db, &points)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Writes readings and returns once they are on disk; writes none if any is invalid (see
/// `Snapshot::write`). Blocks on disk I/O and the store's lock.
pub(crate) fn write_points(db: &Db, points: &[(&str, Point, Quality)]) -> Answer<()> {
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
