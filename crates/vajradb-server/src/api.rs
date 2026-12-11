//! The HTTP/JSON API: routes, handlers and their errors. The endpoints are described in the
//! user guide (docs/user/server.md).

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::sync::Arc;
use std::time::SystemTime;

use axum::Extension;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use datafusion::arrow::datatypes::{DataType, TimeUnit};
use datafusion::common::ScalarValue;
use serde::{Deserialize, Serialize};
use vajradb::archive::{self, Archive};
use vajradb::catalog::{Catalog, Codec, Metadata, Settings, Unit};
use vajradb::codec::Point;
use vajradb::query::{self, Series};
use vajradb::snapshot::{Quality, Snapshot, Unsealed, is_bad};

use crate::Db;
use crate::auth::Tags;
use crate::sql::{self, Round};

/// Most values one query may return.
pub(crate) const MAX_VALUES: i64 = 1_000_000;

/// Most intervals a plot may be cut into, however they are asked for: each gives at most
/// four points.
pub(crate) const MAX_INTERVALS: i64 = MAX_VALUES / 4;

/// How many intervals a plot of `start..=end` is cut into: `intervals`, or else the fewest
/// no wider than `interval` (a width in the data directory's unit) that cover the range (one
/// for an empty range). An error unless exactly one of them is given, positive, and it makes
/// 1 to [`MAX_INTERVALS`] intervals.
pub(crate) fn plot_intervals(
    start: i64,
    end: i64,
    intervals: Option<i64>,
    interval: Option<i64>,
) -> Result<usize, String> {
    let n = match (intervals, interval) {
        (Some(n), None) => n as i128,
        (None, Some(w)) if w > 0 => {
            let width = (end as i128 - start as i128 + 1).max(1);
            (width + w as i128 - 1) / w as i128
        }
        (None, Some(_)) => return Err("interval must be a positive number".into()),
        _ => return Err("give either intervals (a count) or interval (a width)".into()),
    };
    if (1..=MAX_INTERVALS as i128).contains(&n) {
        Ok(n as usize)
    } else if intervals.is_some() {
        Err(format!("intervals must be from 1 to {MAX_INTERVALS}"))
    } else {
        Err(format!(
            "interval is too narrow: it would cut the range into more than {MAX_INTERVALS} intervals"
        ))
    }
}

/// The API's routes, serving `db`, and MCP at `/mcp` (see [`crate::mcp::service`] for
/// `local`). Without [`crate::auth::check`] in front: [`crate::Server::serve`] adds it, around the
/// caller's routes too.
pub fn router(db: Arc<Db>, local: bool) -> Router {
    Router::new()
        .route_service("/mcp", crate::mcp::service(db.clone(), local))
        .route(
            "/tags",
            get(tags)
                .put(set_tag)
                .delete(delete_tag)
                .layer(DefaultBodyLimit::max(MAX_DEFINE_BYTES)),
        )
        .route("/browse", get(browse))
        .route("/points", post(write))
        .route("/snapshot", get(current))
        .route("/recorded", get(recorded))
        .route("/interpolated", get(interpolated))
        .route("/plot", get(plot))
        .route("/time-weighted", get(time_weighted))
        .route("/stats", get(stats))
        .route("/wide", get(wide))
        .route("/server", get(server))
        .route("/purge", post(purge))
        .route("/metrics", get(crate::metrics::metrics))
        .with_state(db)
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

/// A tag, its settings and its metadata, as `PUT /tags` takes them and `GET /tags` gives
/// them. Taken: without `codec` the settings stay (and `dev`, `step` and `max_gap` are
/// refused), else those three default to 0; a metadata field left out stays, one given
/// replaces it (`""`, `{}` or a `stale_after` of 0 clears it). Given: every setting, the
/// metadata fields that are set, and in a list of stale tags `last`.
#[derive(Deserialize, Serialize)]
pub(crate) struct TagSettings {
    pub(crate) tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dev: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) step: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_gap: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    /// The engineering unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) labels: Option<BTreeMap<String, String>>,
    /// Longest the tag should go without a new value, in the directory's unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stale_after: Option<i64>,
    /// In a list of stale tags only: the time of the tag's current value, null if none.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub(crate) last: Option<Option<i64>>,
}

impl TagSettings {
    /// `tag` as the catalog has it: its settings, and its metadata fields that are set.
    pub(crate) fn of(tag: &str, s: Settings, m: &Metadata) -> TagSettings {
        let set = |x: &str| (!x.is_empty()).then(|| x.to_string());
        TagSettings {
            tag: tag.to_string(),
            codec: Some(s.codec.name().to_string()),
            dev: Some(s.dev),
            step: Some(s.step),
            max_gap: Some(s.max_gap),
            description: set(&m.description),
            unit: set(&m.unit),
            labels: (!m.labels.is_empty()).then(|| m.labels.clone()),
            stale_after: (m.stale_after != 0).then_some(m.stale_after),
            last: None,
        }
    }
}

/// Every tag in `catalog` whose name starts with `prefix`, as [`TagSettings`], by name.
pub(crate) fn tags_under<'a>(
    catalog: &'a Catalog,
    prefix: &'a str,
) -> impl Iterator<Item = TagSettings> + 'a {
    (catalog.tags_under(prefix)).map(|(t, s, m)| TagSettings::of(&t, s, &m))
}

/// The header of `GET /tags` naming the unit of the server's timestamps (`s`, `ms`, `us` or
/// `ns`); a server without it is older, and in milliseconds.
const UNIT_HEADER: &str = "vajradb-time-unit";

#[derive(Deserialize)]
struct TagsQuery {
    search: Option<String>,
    path: Option<String>,
    limit: Option<usize>,
    stale: Option<bool>,
    stale_after: Option<i64>,
}

/// Every tag as a list; with `search`, `path`, `limit` or `stale`, [`find_tags`]' answer, as
/// MCP's `find_tags` gives it.
async fn tags(State(db): State<Arc<Db>>, Query(q): Query<TagsQuery>) -> Answer<Response> {
    let stale = stale_filter(q.stale, q.stale_after).map_err(bad_request)?;
    blocking(db, move |db| {
        let stale = stale.map(|age| stale_tags(db, age));
        let catalog = db.catalog.read().unwrap();
        let unit = [(UNIT_HEADER, catalog.unit().name())];
        if q.search.is_none() && q.path.is_none() && q.limit.is_none() && stale.is_none() {
            let tags = Json(tags_under(&catalog, "").collect::<Vec<_>>());
            return Ok((unit, tags).into_response());
        }
        let limit = crate::mcp::tag_limit(q.limit).map_err(bad_request)?;
        let text = q.search.unwrap_or_default();
        let path = q.path.unwrap_or_default();
        let found = find_tags(&catalog, &text, &path, limit, stale.as_ref());
        Ok((unit, Json(found)).into_response())
    })
    .await
}

/// A stale filter's age as [`stale_tags`] takes it, from a request's `stale` and
/// `stale_after`: `None` without `stale`; an error for `stale_after` without `stale` or
/// below 0.
pub(crate) fn stale_filter(
    stale: Option<bool>,
    age: Option<i64>,
) -> Result<Option<Option<i64>>, String> {
    match (stale.unwrap_or(false), age) {
        (_, Some(a)) if a < 0 => Err(format!("stale_after must be at least 0, not {a}")),
        (false, Some(_)) => Err("stale_after goes with stale=true".into()),
        (false, None) => Ok(None),
        (true, age) => Ok(Some(age)),
    }
}

/// `t` as a whole number of `unit` since the Unix epoch (0 before it).
pub(crate) fn since_epoch(t: SystemTime, unit: Unit) -> i64 {
    let d = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let n = match unit {
        Unit::Seconds => d.as_secs() as u128,
        Unit::Milliseconds => d.as_millis(),
        Unit::Microseconds => d.as_micros(),
        Unit::Nanoseconds => d.as_nanos(),
    };
    n as i64
}

/// The stale tags and the time of each one's current value (`None` if it has none), by the
/// server's clock now: with `age`, every tag not updated within it, else the tags with a
/// `stale_after` not updated within theirs ([`Metadata::is_stale`]). Blocks on the store's
/// lock, which it holds for a lookup per tag in the catalog; reads no files.
pub(crate) fn stale_tags(db: &Db, age: Option<i64>) -> HashMap<String, Option<i64>> {
    // The store's lock first, then the catalog's, as the snapshot takes them.
    let store = db.store.lock().unwrap();
    stale_in(&store.snapshot, &db.catalog.read().unwrap(), age)
}

/// [`stale_tags`] with the locks already held.
pub(crate) fn stale_in(
    snapshot: &Snapshot,
    catalog: &Catalog,
    age: Option<i64>,
) -> HashMap<String, Option<i64>> {
    let now = since_epoch(SystemTime::now(), catalog.unit());
    let mut stale = HashMap::new();
    for (tag, _, m) in catalog.tags_under("") {
        let after = m.stale_after;
        let Some(age) = age.or((after != 0).then_some(after)) else {
            continue;
        };
        let last = snapshot.current(&tag).map(|c| c.0.0);
        if Metadata::is_stale(last, now, age) {
            stale.insert(tag, last);
        }
    }
    stale
}

/// Tags found by [`find_tags`], and whether more than its `limit` matched.
#[derive(Serialize)]
pub(crate) struct Found {
    pub(crate) tags: Vec<TagSettings>,
    pub(crate) truncated: bool,
}

/// The first `limit` tags (by name) under `path` (as [`browse_of`] takes it) whose name,
/// description, unit or a label's key or value contains `text`, ignoring case; `""` matches
/// every tag. With `stale` ([`stale_tags`]), only the tags in it, each with its `last` time.
pub(crate) fn find_tags(
    catalog: &Catalog,
    text: &str,
    path: &str,
    limit: usize,
    stale: Option<&HashMap<String, Option<i64>>>,
) -> Found {
    let path = path.trim_end_matches('/');
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{path}/")
    };
    let text = text.to_lowercase();
    let has = |s: &str| s.to_lowercase().contains(&text);
    let mut tags: Vec<_> = tags_under(catalog, &prefix)
        .filter_map(|mut t| match stale {
            None => Some(t),
            Some(s) => {
                t.last = Some(*s.get(&t.tag)?);
                Some(t)
            }
        })
        .filter(|t| {
            has(&t.tag)
                || t.description.as_deref().is_some_and(has)
                || t.unit.as_deref().is_some_and(has)
                || (t.labels.iter().flatten()).any(|(k, v)| has(k) || has(v))
        })
        .take(limit.saturating_add(1))
        .collect();
    let truncated = tags.len() > limit;
    tags.truncate(limit);
    Found { tags, truncated }
}

/// The token's [`Tags`], which the token middleware put on the request; every tag without
/// tokens.
type Limit = Option<Extension<Tags>>;

/// Most tags one `PUT /tags` request may define: a body of this many entries fits in
/// [`MAX_DEFINE_BYTES`] unless they carry long names or metadata.
pub(crate) const MAX_DEFINE: usize = 10_000;

/// Largest `PUT /tags` body taken (axum's default for the other routes is 2 MiB).
pub(crate) const MAX_DEFINE_BYTES: usize = 16 << 20;

/// A `PUT /tags` body: one tag's [`TagSettings`] as an object, or a list of them.
pub(crate) enum Define {
    One(TagSettings),
    Many(Vec<TagSettings>),
}

/// An object or an array, each read as it would be alone, so an object's errors read as they
/// did before arrays were taken.
impl<'de> Deserialize<'de> for Define {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Define;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a tag's settings, or an array of them")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, a: A) -> Result<Define, A::Error> {
                TagSettings::deserialize(MapAccessDeserializer::new(a)).map(Define::One)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, a: A) -> Result<Define, A::Error> {
                Vec::deserialize(SeqAccessDeserializer::new(a)).map(Define::Many)
            }
        }
        d.deserialize_any(Visitor)
    }
}

async fn set_tag(
    State(db): State<Arc<Db>>,
    limit: Limit,
    Json(body): Json<Define>,
) -> Answer<StatusCode> {
    let tags = limit.map(|e| e.0).unwrap_or_default();
    blocking(db, move |db| {
        match body {
            Define::One(t) => define(db, &tags, std::slice::from_ref(&t)).map_err(|(_, e)| e)?,
            Define::Many(list) => {
                if list.len() > MAX_DEFINE {
                    let n = list.len();
                    return Err(bad_request(format!(
                        "{n} tags in one request: at most {MAX_DEFINE}"
                    )));
                }
                define(db, &tags, &list).map_err(|(i, ApiError(status, m))| match i {
                    Some(i) => {
                        let tag = &list[i].tag;
                        ApiError(status, format!("entry {i} ({tag:?}): {m}"))
                    }
                    None => ApiError(status, m),
                })?
            }
        }
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Defines each tag in `list` or changes its settings or metadata (see [`TagSettings`]), in
/// order, so an entry sees the ones before it (a tag defined earlier in the list may then
/// take metadata alone): all of them on disk when it returns, or, on an error, none, with the
/// index of the entry refused (none if the disk failed). An entry is refused for a tag outside `tags` (403), a tag not
/// in the catalog (nor earlier in the list) without `codec` (404), an unknown codec, or
/// settings or metadata the catalog refuses (400). Every entry is checked before any is
/// written. Blocks on disk I/O.
pub(crate) fn define(
    db: &Db,
    tags: &Tags,
    list: &[TagSettings],
) -> Result<(), (Option<usize>, ApiError)> {
    let mut catalog = db.catalog.write().unwrap();
    // The metadata each tag will have, for tags given earlier in the list.
    let mut given: HashMap<&str, Metadata> = HashMap::new();
    let mut defs = Vec::with_capacity(list.len());
    for (i, t) in list.iter().enumerate() {
        let (settings, metadata) = entry(&catalog, &given, tags, t).map_err(|e| (Some(i), e))?;
        let now = metadata
            .clone()
            .or_else(|| given.get(t.tag.as_str()).cloned());
        given.insert(
            &t.tag,
            now.or_else(|| catalog.metadata(&t.tag)).unwrap_or_default(),
        );
        defs.push((t.tag.as_str(), settings, metadata));
    }
    // Every entry is checked, so only the disk can fail here.
    catalog.define_all(defs).map_err(|e| (None, e.into()))
}

/// What [`define`] gives the catalog for `t`, `given` the metadata of the tags earlier in its
/// list; an error if it would be refused.
fn entry(
    catalog: &Catalog,
    given: &HashMap<&str, Metadata>,
    tags: &Tags,
    t: &TagSettings,
) -> Answer<(Option<Settings>, Option<Metadata>)> {
    (tags.check(std::iter::once(t.tag.as_str()))).map_err(forbidden)?;
    let settings = match &t.codec {
        Some(name) => Some(Settings {
            codec: Codec::from_name(name)
                .ok_or_else(|| bad_request(format!("no codec {name:?}")))?,
            dev: t.dev.unwrap_or(0.0),
            step: t.step.unwrap_or(0.0),
            max_gap: t.max_gap.unwrap_or(0),
        }),
        None if t.dev.is_some() || t.step.is_some() || t.max_gap.is_some() => {
            return Err(bad_request("dev, step and max_gap are set with a codec"));
        }
        None => None,
    };
    let old = match given.get(t.tag.as_str()) {
        Some(m) => Some(m.clone()),
        None => catalog.metadata(&t.tag),
    };
    if settings.is_none() && old.is_none() {
        let tag = &t.tag;
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("no tag {tag:?}: give a codec to define it"),
        ));
    }
    let set = t.description.is_some() || t.unit.is_some() || t.labels.is_some();
    let metadata = (set || t.stale_after.is_some()).then(|| {
        let mut m = old.unwrap_or_default();
        if let Some(d) = &t.description {
            m.description = d.clone();
        }
        if let Some(u) = &t.unit {
            m.unit = u.clone();
        }
        if let Some(l) = &t.labels {
            m.labels = l.clone();
        }
        if let Some(a) = t.stale_after {
            m.stale_after = a;
        }
        m
    });
    let check = || -> Result<(), Box<dyn Error + Send + Sync>> {
        vajradb::catalog::check_tag(&t.tag)?;
        settings.as_ref().map_or(Ok(()), Settings::check)?;
        metadata.as_ref().map_or(Ok(()), Metadata::check)
    };
    check()?;
    Ok((settings, metadata))
}

#[derive(Deserialize)]
struct BrowseQuery {
    path: Option<String>,
    limit: Option<usize>,
}

async fn browse(State(db): State<Arc<Db>>, Query(q): Query<BrowseQuery>) -> Answer<Json<Browse>> {
    if q.limit == Some(0) {
        return Err(bad_request("limit must be at least 1"));
    }
    let path = q.path.unwrap_or_default();
    Ok(Json(browse_of(&db.catalog.read().unwrap(), &path, q.limit)))
}

/// What is directly beneath a path: the paths one level down with how many tags each holds,
/// then the tags; `truncated` if `limit` stopped it (paths count before tags).
#[derive(Serialize)]
pub(crate) struct Browse {
    pub(crate) paths: Vec<Child>,
    pub(crate) tags: Vec<TagSettings>,
    pub(crate) truncated: bool,
}

/// A path beneath the one browsed, and the number of tags anywhere under it.
#[derive(Serialize)]
pub(crate) struct Child {
    pub(crate) path: String,
    pub(crate) tags: usize,
}

/// The paths and tags directly beneath `path` (tag names are paths separated by `/`; `""` is
/// the root, and a trailing `/` is ignored), at most `limit` of them together.
pub(crate) fn browse_of(catalog: &Catalog, path: &str, limit: Option<usize>) -> Browse {
    let path = path.trim_end_matches('/');
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{path}/")
    };
    let mut paths: Vec<Child> = vec![];
    let mut tags = vec![];
    for t in tags_under(catalog, &prefix) {
        match t.tag[prefix.len()..].split_once('/') {
            Some((head, _)) => {
                let child = format!("{prefix}{head}");
                // Sorted by name, so a path's tags are next to each other.
                match paths.last_mut() {
                    Some(last) if last.path == child => last.tags += 1,
                    _ => paths.push(Child {
                        path: child,
                        tags: 1,
                    }),
                }
            }
            None => tags.push(t),
        }
    }
    let limit = limit.unwrap_or(usize::MAX);
    let truncated = paths.len() + tags.len() > limit;
    paths.truncate(limit);
    tags.truncate(limit - paths.len());
    Browse {
        paths,
        tags,
        truncated,
    }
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

/// What `POST /purge` answers: the deleted tags whose history is gone, the archive files
/// removed and the bytes freed ([`vajradb::archive::Purged`]).
#[derive(Serialize)]
pub(crate) struct PurgeAnswer {
    tags: Vec<String>,
    files: usize,
    bytes: i64,
}

async fn purge(State(db): State<Arc<Db>>, limit: Limit) -> Answer<Json<PurgeAnswer>> {
    let tags = limit.map(|e| e.0).unwrap_or_default();
    blocking(db, move |db| Ok(Json(purge_all(db, &tags)?))).await
}

/// Purges every deleted tag's history from disk (`Db::purge`) and says what it removed;
/// with nothing deleted, changes nothing. Refused (403) for a token limited to tags, since it
/// applies every tag's deletions. Blocks on disk I/O and, a step at a time, the store's lock.
pub(crate) fn purge_all(db: &Db, tags: &Tags) -> Answer<PurgeAnswer> {
    if let Some(prefix) = tags.prefix() {
        return Err(forbidden(format!(
            "purging removes every deleted tag's history; the token may only write tags \
             starting with {prefix:?}"
        )));
    }
    let p = db
        .purge()
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(PurgeAnswer {
        tags: p.tags,
        files: p.files,
        bytes: p.bytes,
    })
}

/// An error naming the readings more than `--max-ahead` ahead of the server's clock (the
/// first few, and how many), if any; none with the check off.
fn ahead(db: &Db, points: &[(&str, Point, Quality)]) -> Result<(), String> {
    let max = db.running.max_ahead;
    if max.is_zero() {
        return Ok(());
    }
    let unit = db.catalog.read().unwrap().unit();
    let now = SystemTime::now();
    let limit = since_epoch(now + max, unit);
    let ahead: Vec<_> = points.iter().filter(|p| p.1.0 > limit).collect();
    if ahead.is_empty() {
        return Ok(());
    }
    let named: Vec<_> = (ahead.iter().take(5))
        .map(|(tag, (t, _), _)| format!("{tag} at {t}"))
        .collect();
    Err(format!(
        "{} reading(s) more than {} s ahead of the server's clock (now {} {}): {}{}",
        ahead.len(),
        max.as_secs(),
        since_epoch(now, unit),
        unit.name(),
        named.join(", "),
        if ahead.len() > 5 { ", ..." } else { "" }
    ))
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
/// `Snapshot::write`), more than `--max-ahead` ahead of the server's clock (400, naming
/// them), or for a tag outside `tags` (403). Blocks on disk I/O and the store's lock.
pub(crate) fn write_points(db: &Db, tags: &Tags, points: &[(&str, Point, Quality)]) -> Answer<()> {
    let refused = |e| {
        db.metrics.write(points.len(), false, None);
        e
    };
    ahead(db, points).map_err(bad_request).map_err(refused)?;
    (tags.check(points.iter().map(|p| p.0)))
        .map_err(forbidden)
        .map_err(refused)?;
    let mut store = db.store.lock().unwrap();
    let started = std::time::Instant::now();
    let written = db.subscribers.write(&mut store.snapshot, points);
    let took = started.elapsed();
    db.metrics.store(&store, false);
    drop(store);
    db.metrics.write(points.len(), written.is_ok(), Some(took));
    written?;
    Ok(())
}

/// A point in an answer. `v` is null where there is no value: in a Bad interval, outside
/// the stored points (where `q` is null too), or with `bad=null`, at a Bad stored point.
#[derive(Serialize)]
struct Out {
    t: i64,
    v: Option<f64>,
    q: Option<Quality>,
}

impl Out {
    /// A stored point; its value null if it is Bad and `null_bad`.
    fn stored(null_bad: bool) -> impl Fn((Point, Quality)) -> Out {
        move |((t, v), q)| Out {
            t,
            v: (!(null_bad && is_bad(q))).then_some(v),
            q: Some(q),
        }
    }
}

/// Whether a `bad` parameter asks for a Bad stored point's value as null (`null`) rather
/// than as stored (`stored`, the default); 400 for any other value.
fn null_bad(bad: Option<&str>) -> Answer<bool> {
    match bad {
        None | Some("stored") => Ok(false),
        Some("null") => Ok(true),
        Some(other) => Err(bad_request(format!(
            "bad must be null or stored, not {other:?}"
        ))),
    }
}

#[derive(Deserialize)]
struct TagQuery {
    tag: String,
}

#[derive(Deserialize)]
struct SnapshotQuery {
    tag: String,
    bad: Option<String>,
}

/// Most tags one query may name.
pub(crate) const MAX_TAGS: usize = 100;

/// The parameters of a query over a time range: one or more tags (`tag` repeated), `start`,
/// `end`, and the query's own. Parameters it does not know are ignored.
#[derive(Default)]
struct RangeQuery {
    tags: Vec<String>,
    start: String,
    end: String,
    interval: Option<i64>,
    intervals: Option<i64>,
    limit: Option<i64>,
    /// `bad=null`: a Bad stored point's value as null.
    null_bad: bool,
    /// `format=csv`, rather than `json`, the default.
    csv: bool,
}

/// A time as a whole number in `unit`: a whole number as it is, or an RFC 3339 timestamp
/// (with `Z` or an offset) converted exactly, a time finer than the unit rounded as `round`
/// says; an error naming `text` if it is neither, or does not fit in 64 bits in `unit`.
pub(crate) fn time(text: &str, unit: Unit, round: Round) -> Result<i64, String> {
    if let Ok(t) = text.trim().parse::<i64>() {
        return Ok(t);
    }
    let nanos = DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()));
    let t = ScalarValue::Utf8(Some(text.to_string()))
        .cast_to(&nanos)
        .ok()
        .filter(|t| !t.is_null())
        .ok_or_else(|| {
            format!("{text:?} is not a time: give a whole number or an RFC 3339 timestamp")
        })?;
    sql::whole(&t, unit, round)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{text:?} is not a time"))
}

impl RangeQuery {
    /// The query string's `pairs` as a [`RangeQuery`]; 400 for a missing tag, `start` or
    /// `end`, a number that is not one, a tag given twice, or more than [`MAX_TAGS`] tags.
    fn parse(pairs: Vec<(String, String)>) -> Answer<RangeQuery> {
        let mut q = RangeQuery::default();
        let (mut start, mut end) = (None, None);
        for (key, value) in pairs {
            let number = |v: &str| {
                let n = v.trim().parse::<i64>();
                n.map(Some)
                    .map_err(|_| bad_request(format!("{key} must be a whole number")))
            };
            match key.as_str() {
                "tag" if q.tags.len() == MAX_TAGS => {
                    return Err(bad_request(format!("at most {MAX_TAGS} tags")));
                }
                "tag" if q.tags.contains(&value) => {
                    return Err(bad_request(format!("tag {value:?} is given twice")));
                }
                "tag" => q.tags.push(value),
                "start" => start = Some(value),
                "end" => end = Some(value),
                "interval" => q.interval = number(&value)?,
                "intervals" => q.intervals = number(&value)?,
                "limit" => q.limit = number(&value)?,
                "bad" => q.null_bad = null_bad(Some(&value))?,
                "format" => {
                    q.csv = match value.as_str() {
                        "json" => false,
                        "csv" => true,
                        _ => return Err(bad_request("format must be json or csv")),
                    }
                }
                _ => {}
            }
        }
        if q.tags.is_empty() {
            return Err(bad_request("tag is missing"));
        }
        q.start = start.ok_or_else(|| bad_request("start is missing"))?;
        q.end = end.ok_or_else(|| bad_request("end is missing"))?;
        Ok(q)
    }

    /// `start` and `end` in the data directory's unit, rounded inwards (as SQL and MCP round
    /// them), so the range holds exactly the stored points it would at a finer unit.
    fn times(&self, db: &Db) -> Answer<(i64, i64)> {
        let unit = db.catalog.read().unwrap().unit();
        let start =
            time(&self.start, unit, Round::Up).map_err(|e| bad_request(format!("start: {e}")))?;
        let end =
            time(&self.end, unit, Round::Down).map_err(|e| bad_request(format!("end: {e}")))?;
        Ok((start, end))
    }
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

/// `read` on a view of the archive and the snapshot ([`Db::view`]) and `tag`'s codec, without
/// the store's lock; 404 if the catalog doesn't have it.
fn read<T>(
    db: &Db,
    tag: &str,
    read: impl FnOnce(&Archive, &dyn Unsealed, Codec) -> vajradb::file::Result<T>,
) -> Answer<T> {
    let settings = db.catalog.read().unwrap().get(tag);
    let settings =
        settings.ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no tag {tag:?}")))?;
    let view = db.view([tag]);
    #[cfg(test)]
    if let Some(reading) = &db.reading {
        reading();
    }
    read(&view.archive, &view.snapshot, settings.codec)
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn current(State(db): State<Arc<Db>>, Query(q): Query<SnapshotQuery>) -> Answer<Json<Out>> {
    let null_bad = null_bad(q.bad.as_deref())?;
    blocking(db, move |db| {
        let current = db.store.lock().unwrap().snapshot.current(&q.tag);
        let current = current
            .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no value for {:?}", q.tag)))?;
        Ok(Json(Out::stored(null_bad)(current)))
    })
    .await
}

/// A page of recorded points, and where the next page starts: `null` once the range is done.
#[derive(Serialize)]
struct Page {
    points: Vec<Out>,
    next: Option<i64>,
}

/// The query's pairs, repeated keys kept (`tag`).
type Pairs = Query<Vec<(String, String)>>;

/// `one`'s answer for each of `tags`: for one tag its answer alone, for several an object
/// of the answers by tag.
fn per_tag<T: Serialize>(
    tags: &[String],
    mut one: impl FnMut(&str) -> Answer<T>,
) -> Answer<Response> {
    if let [tag] = tags {
        return Ok(Json(one(tag)?).into_response());
    }
    let mut all = BTreeMap::new();
    for tag in tags {
        all.insert(tag.as_str(), one(tag)?);
    }
    Ok(Json(all).into_response())
}

/// The stored points in the range; with `limit`, at most that many per tag as a [`Page`]
/// each.
async fn recorded(State(db): State<Arc<Db>>, Query(pairs): Pairs) -> Answer<Response> {
    let q = RangeQuery::parse(pairs)?;
    let most = MAX_VALUES / q.tags.len() as i64;
    let limit = match q.limit {
        None => None,
        Some(n) if (1..=most).contains(&n) => Some(n as usize),
        Some(_) => return Err(bad_request(format!("limit must be from 1 to {most}"))),
    };
    blocking(db, move |db| {
        let (start, end) = q.times(db)?;
        let Some(limit) = limit else {
            return per_tag(&q.tags, |tag| {
                let s = series(db, tag, start, end)?;
                let points = s
                    .recorded(start, end)
                    .into_iter()
                    .map(Out::stored(q.null_bad));
                Ok(points.collect::<Vec<_>>())
            });
        };
        per_tag(&q.tags, |tag| {
            let (points, next) = page(db, tag, start, end, limit)?;
            let points = points.into_iter().map(Out::stored(q.null_bad)).collect();
            Ok(Page { points, next })
        })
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

async fn interpolated(State(db): State<Arc<Db>>, Query(pairs): Pairs) -> Answer<Response> {
    let q = RangeQuery::parse(pairs)?;
    let interval = q
        .interval
        .filter(|&i| i > 0)
        .ok_or_else(|| bad_request("interval must be a positive number"))?;
    blocking(db, move |db| {
        let (start, end) = q.times(db)?;
        let each = (end as i128 - start as i128) / interval as i128 + 1;
        if end < start || each * q.tags.len() as i128 > MAX_VALUES as i128 {
            return Err(bad_request(format!(
                "need start <= end and at most {MAX_VALUES} values, all tags together"
            )));
        }
        per_tag(&q.tags, |tag| {
            let values = series(db, tag, start, end)?.interpolated(start, end, interval);
            Ok(values
                .into_iter()
                .map(|(t, at)| Out {
                    t,
                    v: at.and_then(|a| a.0),
                    q: at.map(|a| a.1),
                })
                .collect::<Vec<_>>())
        })
    })
    .await
}

async fn plot(State(db): State<Arc<Db>>, Query(pairs): Pairs) -> Answer<Response> {
    let q = RangeQuery::parse(pairs)?;
    blocking(db, move |db| {
        let (start, end) = q.times(db)?;
        let intervals = plot_intervals(start, end, q.intervals, q.interval).map_err(bad_request)?;
        if intervals * q.tags.len() > MAX_INTERVALS as usize {
            return Err(bad_request(format!(
                "at most {MAX_INTERVALS} intervals, all tags together"
            )));
        }
        per_tag(&q.tags, |tag| {
            let plot = plot_of(db, tag, start, end, intervals)?;
            Ok(plot
                .into_iter()
                .map(Out::stored(q.null_bad))
                .collect::<Vec<_>>())
        })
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

async fn time_weighted(State(db): State<Arc<Db>>, Query(pairs): Pairs) -> Answer<Response> {
    let q = RangeQuery::parse(pairs)?;
    blocking(db, move |db| {
        let (start, end) = q.times(db)?;
        per_tag(&q.tags, |tag| {
            let (integral, duration) = time_weighted_of(db, tag, start, end)?;
            Ok(TimeWeighted {
                average: (duration > 0).then(|| integral / duration as f64),
                integral,
                duration,
            })
        })
    })
    .await
}

/// [`Series::stats`] of one interval as an answer: `t` to `t_end`, and the times of the
/// minimum and maximum. HTTP, MCP and SQL give the same fields.
#[derive(Serialize)]
pub(crate) struct Stats {
    pub(crate) t: i64,
    pub(crate) t_end: i64,
    pub(crate) count: usize,
    pub(crate) event_average: Option<f64>,
    pub(crate) time_average: Option<f64>,
    pub(crate) min: Option<f64>,
    pub(crate) min_t: Option<i64>,
    pub(crate) max: Option<f64>,
    pub(crate) max_t: Option<i64>,
    pub(crate) range: Option<f64>,
    pub(crate) std_dev: Option<f64>,
    pub(crate) percent_good: Option<f64>,
}

/// How many intervals `interval` cuts `start..=end` into, as [`Series::stats`] cuts it (one
/// without `interval`); an error unless `start <= end`, `interval` is positive and the count
/// times `tags` is at most [`MAX_INTERVALS`].
pub(crate) fn stats_intervals(
    start: i64,
    end: i64,
    interval: Option<i64>,
    tags: usize,
) -> Result<i64, String> {
    if end < start {
        return Err("need start <= end".into());
    }
    let n = match interval {
        None => 1,
        Some(w) if w > 0 => ((end as i128 - start as i128 + w as i128 - 1) / w as i128).max(1),
        Some(_) => return Err("interval must be a positive number".into()),
    };
    if n * tags as i128 > MAX_INTERVALS as i128 {
        return Err(format!(
            "at most {MAX_INTERVALS} intervals, all tags together: give a wider interval"
        ));
    }
    Ok(n as i64)
}

/// [`Series::stats`] of `tag` from `start` to `end` per `interval`, or over the whole range
/// without one, checked as [`stats_intervals`] checks it for one tag.
pub(crate) fn stats_of(
    db: &Db,
    tag: &str,
    start: i64,
    end: i64,
    interval: Option<i64>,
) -> Answer<Vec<Stats>> {
    stats_intervals(start, end, interval, 1).map_err(bad_request)?;
    let width = interval.unwrap_or_else(|| end.saturating_sub(start).max(1));
    let stats = series(db, tag, start, end)?.stats(start, end, width);
    Ok(stats
        .into_iter()
        .map(|s| Stats {
            t: s.start,
            t_end: s.end,
            count: s.count,
            event_average: s.event_average,
            time_average: s.time_average,
            min: s.min.map(|p| p.1),
            min_t: s.min.map(|p| p.0),
            max: s.max.map(|p| p.1),
            max_t: s.max.map(|p| p.0),
            range: s.range,
            std_dev: s.std_dev,
            percent_good: s.percent_good,
        })
        .collect())
}

async fn stats(State(db): State<Arc<Db>>, Query(pairs): Pairs) -> Answer<Response> {
    let q = RangeQuery::parse(pairs)?;
    blocking(db, move |db| {
        let (start, end) = q.times(db)?;
        stats_intervals(start, end, q.interval, q.tags.len()).map_err(bad_request)?;
        per_tag(&q.tags, |tag| stats_of(db, tag, start, end, q.interval))
    })
    .await
}

/// Many tags on one grid ([`query::wide`]): `times`, and for each of `tags`, its column of
/// values there.
pub(crate) struct Wide {
    pub(crate) times: Vec<i64>,
    pub(crate) tags: Vec<String>,
    pub(crate) columns: Vec<Vec<Option<query::Reading>>>,
}

/// [`query::wide`] of `tags` (each with its codec), checked: 400 unless `interval` is
/// positive, `start <= end`, the rows times the tags are at most `most`, there are at most
/// [`MAX_TAGS`] tags and no two of the columns (`t`, each tag, each tag's `.q`) share a name;
/// 404 for a tag not in the catalog.
pub(crate) fn wide_of(
    db: &Db,
    tags: &[String],
    start: i64,
    end: i64,
    interval: i64,
    most: i64,
) -> Answer<Wide> {
    if interval <= 0 {
        return Err(bad_request("interval must be a positive number"));
    }
    let rows = (end as i128 - start as i128) / interval as i128 + 1;
    if end < start || rows * tags.len() as i128 > most as i128 {
        return Err(bad_request(format!(
            "need start <= end and at most {most} values, all tags together"
        )));
    }
    if tags.is_empty() || tags.len() > MAX_TAGS {
        return Err(bad_request(format!("give 1 to {MAX_TAGS} tags")));
    }
    let mut names = std::collections::HashSet::from(["t".to_string()]);
    for tag in tags {
        for name in [tag.clone(), format!("{tag}.q")] {
            if !names.insert(name.clone()) {
                return Err(bad_request(format!("two columns would be named {name:?}")));
            }
        }
    }
    let codecs = {
        let catalog = db.catalog.read().unwrap();
        let mut codecs = Vec::new();
        for tag in tags {
            let s = catalog.get(tag);
            let s = s.ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no tag {tag:?}")))?;
            codecs.push((tag.as_str(), s.codec));
        }
        codecs
    };
    let view = db.view(codecs.iter().map(|c| c.0));
    let columns = query::wide(&view.archive, &view.snapshot, &codecs, start, end, interval)
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Wide {
        times: (start..=end).step_by(interval as usize).collect(),
        tags: tags.to_vec(),
        columns,
    })
}

impl Wide {
    /// One object per time: `t`, each tag's value (null where Bad or outside its stored
    /// points) and its quality as `<tag>.q` (null outside its stored points).
    pub(crate) fn rows(&self) -> Vec<serde_json::Map<String, serde_json::Value>> {
        (self.times.iter().enumerate())
            .map(|(i, &t)| {
                let mut row = serde_json::Map::new();
                row.insert("t".into(), t.into());
                for (tag, column) in self.tags.iter().zip(&self.columns) {
                    let (v, q) = column[i].map_or((None, None), |(v, q)| (v, Some(q)));
                    row.insert(tag.clone(), v.into());
                    row.insert(format!("{tag}.q"), q.into());
                }
                row
            })
            .collect()
    }

    /// The same as CSV: a header `t,<tag>,<tag>.q,...` (a name quoted where it holds a
    /// comma, quote or line break), then a line per time, a missing value or quality empty.
    pub(crate) fn csv(&self) -> String {
        use std::fmt::Write;
        let mut out = String::from("t");
        for tag in &self.tags {
            let _ = write!(
                out,
                ",{},{}",
                csv_field(tag),
                csv_field(&format!("{tag}.q"))
            );
        }
        out.push('\n');
        for (i, t) in self.times.iter().enumerate() {
            let _ = write!(out, "{t}");
            for column in &self.columns {
                match column[i] {
                    // `{:?}` gives the shortest text that parses back to the same f64.
                    Some((Some(v), q)) => write!(out, ",{v:?},{q}"),
                    Some((None, q)) => write!(out, ",,{q}"),
                    None => write!(out, ",,"),
                }
                .expect("a String takes any text");
            }
            out.push('\n');
        }
        out
    }
}

/// `s` as a CSV field: quoted, with quotes doubled, if it holds a comma, quote or line break.
fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Many tags interpolated onto one grid, as JSON rows or CSV (`format=csv`).
async fn wide(State(db): State<Arc<Db>>, Query(pairs): Pairs) -> Answer<Response> {
    let q = RangeQuery::parse(pairs)?;
    let interval = q
        .interval
        .ok_or_else(|| bad_request("interval must be a positive number"))?;
    blocking(db, move |db| {
        let (start, end) = q.times(db)?;
        let wide = wide_of(db, &q.tags, start, end, interval, MAX_VALUES)?;
        Ok(if q.csv {
            let csv = [(axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8")];
            (csv, wide.csv()).into_response()
        } else {
            Json(wide.rows()).into_response()
        })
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
    /// `--max-ahead`, in seconds: how far ahead of the server's clock a reading may be; 0
    /// with the check off.
    max_ahead: u64,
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
    let last_seal = r.last_seal.lock().unwrap().map(|t| since_epoch(t, unit));
    let mut s = Server {
        version: env!("CARGO_PKG_VERSION"),
        unit: unit.name(),
        seal_every: r.seal_every.as_secs(),
        format: r.format.extension(),
        max_ahead: r.max_ahead.as_secs(),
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
    // ponytail: counted by name (`archive::kind`), not from the archive's index, so a query
    // never waits on the store's lock for it.
    for e in std::fs::read_dir(r.dir.join("archive"))
        .map_err(io)?
        .flatten()
    {
        match archive::kind(&e.file_name().to_string_lossy()) {
            Some(archive::Kind::Data) => s.data_files += 1,
            Some(archive::Kind::Late) => s.late_files += 1,
            Some(archive::Kind::Summary) => s.summary_files += 1,
            // The compaction journal, a file being written, a file of another tool's.
            None => {}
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
