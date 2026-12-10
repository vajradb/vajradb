//! Subscriptions to new readings: `GET /subscribe` answers with server-sent events, each
//! reading of the tags asked for as it is written, once it is on disk. From a cursor, the
//! stored points after it come first. Described in the user guide (docs/user/server.md); how
//! it fits the server's single write path in docs/design.md ("Where the server can be
//! extended").

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc};
use vajradb::codec::Point;
use vajradb::query::Series;
use vajradb::snapshot::{Quality, Snapshot};

use crate::Db;
use crate::api::{MAX_TAGS, time};
use crate::sql::Round;

/// Readings kept for subscribers that have not taken them yet, shared by all of them; a
/// subscriber further behind is dropped.
const BACKLOG: usize = 65_536;

/// Events waiting to be sent on one subscriber's connection.
const QUEUE: usize = 256;

/// Most stored points one tag catches up from a cursor.
const CATCH_UP: usize = 100_000;

/// Hands each reading written to the subscribers, in the order written.
pub(crate) struct Hub {
    sender: broadcast::Sender<Message>,
    /// The last batch handed out; read and changed under the store's lock.
    seq: AtomicU64,
}

#[derive(Clone)]
enum Message {
    Written(Arc<Written>),
    /// The server is stopping.
    Stop,
}

/// A reading, and the batch it was written in.
struct Written {
    seq: u64,
    reading: Reading,
}

/// A reading as an event gives it; `v` is null where it is not finite.
#[derive(Serialize)]
struct Reading {
    tag: String,
    t: i64,
    v: f64,
    q: Quality,
    /// Not after the tag's current value when written (see `Snapshot::write`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    late: bool,
}

impl Hub {
    pub(crate) fn new() -> Hub {
        Hub {
            sender: broadcast::channel(BACKLOG).0,
            seq: AtomicU64::new(0),
        }
    }

    /// Writes `points` to `snapshot` ([`Snapshot::write`]) and, once they are on disk, hands
    /// them to the subscribers, each marked late or not. Never waits for a subscriber. Call
    /// with the store's lock held, so subscribers get batches in the order written and a
    /// catch-up read under the lock knows which batches it holds.
    pub(crate) fn write(
        &self,
        snapshot: &mut Snapshot,
        points: &[(&str, Point, Quality)],
    ) -> vajradb::file::Result<()> {
        if self.sender.receiver_count() == 0 {
            return snapshot.write(points);
        }
        // Late as the snapshot decides it: not after the tag's current value, which each
        // point on time moves.
        let mut current: HashMap<&str, Option<i64>> = HashMap::new();
        let readings: Vec<_> = (points.iter())
            .map(|&(tag, (t, v), q)| {
                let c = current
                    .entry(tag)
                    .or_insert_with(|| snapshot.current(tag).map(|p| p.0.0));
                let late = c.is_some_and(|c| t <= c);
                if !late {
                    *c = Some(t);
                }
                let tag = tag.to_string();
                Reading { tag, t, v, q, late }
            })
            .collect();
        snapshot.write(points)?;
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        for reading in readings {
            let _ = (self.sender).send(Message::Written(Arc::new(Written { seq, reading })));
        }
        Ok(())
    }

    /// Ends every subscription, as the server stops.
    pub(crate) fn stop(&self) {
        let _ = self.sender.send(Message::Stop);
    }
}

/// The tags a subscription follows: those named, and every tag starting with `path`.
struct Filter {
    tags: HashSet<String>,
    path: Option<String>,
}

impl Filter {
    fn matches(&self, tag: &str) -> bool {
        self.tags.contains(tag) || self.path.as_ref().is_some_and(|p| tag.starts_with(p))
    }
}

/// `GET /subscribe?tag=..&path=..&after=..`: an event stream of the readings written to the
/// tags named (`tag`, repeated) and the tags starting with `path`; with `after`, the stored
/// points after it first. 400 without `tag` or `path`, for a bad `after`, or for a cursor
/// over more than [`MAX_TAGS`] tags; 404 for a tag named that the catalog does not have.
pub(crate) async fn subscribe(
    State(db): State<Arc<Db>>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Response {
    let mut filter = Filter {
        tags: HashSet::new(),
        path: None,
    };
    let mut after = None;
    for (key, value) in pairs {
        match key.as_str() {
            "tag" => drop(filter.tags.insert(value)),
            "path" => filter.path = Some(value),
            "after" => after = Some(value),
            _ => {}
        }
    }
    let catch_up = {
        let catalog = db.catalog.read().unwrap();
        if filter.tags.is_empty() && filter.path.is_none() {
            return (StatusCode::BAD_REQUEST, "give tag or path").into_response();
        }
        if let Some(tag) = filter.tags.iter().find(|t| catalog.get(t).is_none()) {
            return (StatusCode::NOT_FOUND, format!("no tag {tag:?}")).into_response();
        }
        match after.map(|a| time(&a, catalog.unit(), Round::Down)) {
            None => None,
            Some(Err(e)) => {
                return (StatusCode::BAD_REQUEST, format!("after: {e}")).into_response();
            }
            Some(Ok(after)) => {
                let under = (catalog.tags())
                    .map(|(t, _)| t)
                    .filter(|t| {
                        filter
                            .path
                            .as_ref()
                            .is_some_and(|p| t.starts_with(p.as_str()))
                    })
                    .filter(|t| !filter.tags.contains(*t));
                let tags: Vec<String> = (filter.tags.iter().map(String::as_str))
                    .chain(under)
                    .map(String::from)
                    .collect();
                if tags.len() > MAX_TAGS {
                    let message = format!("after: a cursor covers at most {MAX_TAGS} tags");
                    return (StatusCode::BAD_REQUEST, message).into_response();
                }
                Some((after.saturating_add(1), tags))
            }
        }
    };
    // Before the catch-up, so no batch falls between the two.
    let live = db.subscribers.sender.subscribe();
    let (tx, rx) = mpsc::channel(QUEUE);
    tokio::spawn(feed(db, filter, catch_up, live, tx));
    let events = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|e| (Ok::<_, Infallible>(e), rx))
    });
    Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response()
}

fn dropped(message: String) -> Event {
    Event::default().event("dropped").data(message)
}

/// Sends a subscriber its events: the catch-up, if any, then each matching reading written,
/// until the connection closes, the subscriber falls [`BACKLOG`] readings behind (a `dropped`
/// event) or the server stops.
async fn feed(
    db: Arc<Db>,
    filter: Filter,
    catch_up: Option<(i64, Vec<String>)>,
    mut live: broadcast::Receiver<Message>,
    tx: mpsc::Sender<Event>,
) {
    // The last batch each tag's catch-up holds.
    let mut caught = HashMap::new();
    if let Some((start, tags)) = catch_up {
        let sender = tx.clone();
        let read = move || catch_up_from(&db, start, &tags, &sender);
        match tokio::task::spawn_blocking(read).await {
            Ok(Some(c)) => caught = c,
            _ => return,
        }
    }
    loop {
        let message = tokio::select! {
            m = live.recv() => m,
            () = tx.closed() => return,
        };
        let written = match message {
            Ok(Message::Written(w)) => w,
            Ok(Message::Stop) | Err(RecvError::Closed) => return,
            Err(RecvError::Lagged(n)) => {
                let message = format!("too slow: {n} readings behind; subscribe again");
                let _ = tx.send(dropped(message)).await;
                return;
            }
        };
        let r = &written.reading;
        if filter.matches(&r.tag) && caught.get(&r.tag).is_none_or(|&s| written.seq > s) {
            let event = Event::default().event("reading").json_data(r);
            if tx.send(event.expect("a reading serializes")).await.is_err() {
                return;
            }
        }
    }
}

/// Sends `recorded` events for each of `tags`' stored points from `start` on, and returns the
/// last batch each tag's points hold; `None` once the connection closed or, after a `dropped`
/// event, for a tag with more than [`CATCH_UP`] points or a read that failed. Blocks on the
/// store's lock (only to take a view of the tag, [`crate::View`]) and disk I/O.
fn catch_up_from(
    db: &Db,
    start: i64,
    tags: &[String],
    tx: &mpsc::Sender<Event>,
) -> Option<HashMap<String, u64>> {
    let mut caught = HashMap::new();
    for tag in tags {
        let Some(settings) = db.catalog.read().unwrap().get(tag) else {
            continue; // deleted since
        };
        // The view and the last batch it holds taken together, under the store's lock, which
        // writes hold while they number their batch; read without it.
        let (view, seq) = {
            let store = db.store.lock().unwrap();
            let view = crate::View {
                archive: store.archive.clone(),
                snapshot: store.snapshot.view([tag.as_str()]),
            };
            (view, db.subscribers.seq.load(Ordering::Relaxed))
        };
        let end = (view.archive.end_for(tag, start, CATCH_UP + 1)).unwrap_or(i64::MAX);
        let series = Series::of(
            &view.archive,
            &view.snapshot,
            tag,
            settings.codec,
            start,
            end,
        );
        drop(view);
        let points = match series {
            Ok(s) => s.recorded(start, end),
            Err(e) => {
                let _ = tx.blocking_send(dropped(format!("{tag}: {e}")));
                return None;
            }
        };
        if points.len() > CATCH_UP {
            let message = format!(
                "{tag}: more than {CATCH_UP} points after the cursor; read them with /recorded, \
                 then subscribe from the last"
            );
            let _ = tx.blocking_send(dropped(message));
            return None;
        }
        for ((t, v), q) in points {
            let tag = tag.clone();
            let r = Reading {
                tag,
                t,
                v,
                q,
                late: false,
            };
            let event = Event::default().event("recorded").json_data(r);
            tx.blocking_send(event.expect("a point serializes")).ok()?;
        }
        caught.insert(tag.clone(), seq);
    }
    Some(caught)
}
