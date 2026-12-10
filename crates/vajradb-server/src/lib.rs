//! The VajraDB historian server as a library: what the `vajradb-server` binary runs, for a
//! program that runs the same server with routes and middleware of its own (see
//! docs/design.md, "Where the server can be extended").
//!
//! The server takes points over HTTP, logs them in the snapshot's write-ahead log before
//! acknowledging them, seals them into the archive periodically and on shutdown, and answers
//! the historian queries over HTTP/JSON, SQL (Arrow Flight SQL) and MCP (at `/mcp` on the same
//! listener), and serves a web page for browsing tags and their trends at `/`. The endpoints
//! and how to set up tokens and TLS are described in the user guide (docs/user/server.md).
//!
//! ```no_run
//! # async fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//! use axum::{Extension, routing::get};
//! use vajradb_server::{Config, Role, Server};
//!
//! let config = Config::parse(std::env::args().skip(1))?;
//! Server::open(config)
//!     .await?
//!     .with_router(|r| {
//!         r.route("/hello", get(|Extension(role): Extension<Role>| async move {
//!             format!("hello, {role}")
//!         }))
//!     })
//!     .serve()
//!     .await
//! # }
//! ```

use std::collections::HashMap;
use std::error::Error;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime};

use axum::Router;
use axum_server::tls_rustls::RustlsConfig;
use vajradb::archive::{Archive, Change, Purged};
use vajradb::catalog::{Catalog, Codec, Unit};
use vajradb::file::Format;
use vajradb::snapshot::Snapshot;

mod api;
mod auth;
mod mcp;
mod metrics;
mod page;
mod sql;
mod subscribe;

pub use auth::{Role, Tags};

/// An error starting or running the server, as the binary prints it.
pub type BoxError = Box<dyn Error + Send + Sync>;

/// The command-line usage, as `--help` prints it.
pub const USAGE: &str = "usage: vajradb-server [--dir DIR] [--listen ADDR] [--seal-every SECONDS] \
[--format vortex|parquet] [--unit s|ms|us|ns] [--tokens FILE] [--tls-cert FILE --tls-key FILE] [--flight ADDR] \
[--threads N] [--max-ahead SECONDS]
  --dir         data directory (default: data)
  --listen      address to serve HTTP on (default: 127.0.0.1:8650)
  --seal-every  seconds between seals (default: 600)
  --format      file format for new archive files (default: vortex)
  --unit        unit of the timestamps, set when the data directory is created (default:
                the directory's own, ms for a new one); another unit than the directory's
                is an error
  --tokens      file of accepted tokens' hashes and roles (default: none, no authentication)
  --tls-cert    certificate chain (PEM) to serve HTTPS with, together with --tls-key
  --tls-key     the certificate's private key (PEM)
  --flight      address to serve SQL over Arrow Flight SQL on (default: none, off)
  --threads     worker threads answering requests (default: one per CPU core); disk work
                and queries run on extra threads started as needed, which end when idle
  --max-ahead   seconds a reading may be ahead of the server's clock; a batch with one
                further ahead is refused (default: 600; 0 turns the check off)";

/// Late files that make the server compact after a seal (see docs/design.md, Storage).
const COMPACT_AT: usize = 16;

/// Longest a stop waits for requests in flight.
const DRAIN: Duration = Duration::from_secs(30);

/// The server's options, as in [`USAGE`]; [`Default`] gives each option's default.
#[derive(Clone, Debug)]
pub struct Config {
    pub dir: PathBuf,
    pub listen: String,
    pub seal_every: Duration,
    pub format: Format,
    pub unit: Option<Unit>,
    pub tokens: Option<PathBuf>,
    /// Certificate chain and private key (PEM).
    pub tls: Option<(PathBuf, PathBuf)>,
    pub flight: Option<String>,
    /// Worker threads; `None` for tokio's default, one per CPU core. Read by the binary,
    /// which builds the runtime; a caller of [`Server::serve`] builds its own.
    pub threads: Option<usize>,
    /// How far ahead of the server's clock a reading may be; zero takes any time.
    pub max_ahead: Duration,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            dir: "data".into(),
            listen: "127.0.0.1:8650".into(),
            seal_every: Duration::from_secs(600),
            format: Format::Vortex,
            unit: None,
            tokens: None,
            tls: None,
            flight: None,
            threads: None,
            max_ahead: Duration::from_secs(600),
        }
    }
}

impl Config {
    /// Parses command-line arguments (without the program's name), as the binary does. An
    /// error is a message for the user, naming the argument. `-h` or `--help` prints
    /// [`USAGE`] and exits the process.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Config, String> {
        let mut c = Config::default();
        let (mut cert, mut key) = (None, None);
        let mut args = args.into_iter();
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
                "--unit" => {
                    let u = value()?;
                    c.unit = Some(Unit::from_name(&u).ok_or(format!("--unit: no unit {u:?}"))?);
                }
                "--tokens" => c.tokens = Some(value()?.into()),
                "--tls-cert" => cert = Some(value()?.into()),
                "--tls-key" => key = Some(value()?.into()),
                "--flight" => c.flight = Some(value()?),
                "--threads" => {
                    let n: usize = value()?.parse().map_err(|e| format!("--threads: {e}"))?;
                    if n == 0 {
                        return Err("--threads: at least 1".into());
                    }
                    c.threads = Some(n);
                }
                "--max-ahead" => {
                    let secs: u64 = value()?.parse().map_err(|e| format!("--max-ahead: {e}"))?;
                    c.max_ahead = Duration::from_secs(secs);
                }
                "-h" | "--help" => {
                    println!("{USAGE}");
                    std::process::exit(0);
                }
                _ => return Err(format!("unknown argument {arg:?}\n{USAGE}")),
            }
        }
        c.tls = match (cert, key) {
            (Some(cert), Some(key)) => Some((cert, key)),
            (None, None) => None,
            _ => return Err("--tls-cert and --tls-key go together".into()),
        };
        Ok(c)
    }
}

/// The historian's subsystems. The catalog has its own lock because the snapshot looks
/// settings up in it while writing. Locks are taken in the order `maintenance`, `store`,
/// `catalog`, and the store's is never held while waiting for the maintenance lock, nor
/// while a change waits for the queries reading its old files (`Db::change`).
struct Db {
    catalog: Arc<RwLock<Catalog>>,
    /// Held to write, seal and apply a change, and by a query only to take its [`View`].
    store: Mutex<Store>,
    /// Held through a change to the archive's files (merge, compaction, a purge step) and a
    /// deletion, so one runs at a time: a change writes its files without the store's lock
    /// (see `Db::change`), and only seals may come in between.
    maintenance: Mutex<()>,
    /// Called while a change's files are written, before it is applied; for tests.
    #[cfg(test)]
    building: Option<Box<dyn Fn() + Send + Sync>>,
    /// Called by a query once it has its view, before it reads; for tests.
    #[cfg(test)]
    reading: Option<Box<dyn Fn() + Send + Sync>>,
    running: Running,
    metrics: metrics::Metrics,
    /// Hands readings written to subscribers (`GET /subscribe`).
    subscribers: subscribe::Hub,
    /// The data directory's lock, held while the server is.
    _lock: std::fs::File,
}

/// How the server runs, for `GET /server` and MCP's `server` tool. `dir` is never answered.
struct Running {
    dir: PathBuf,
    seal_every: Duration,
    format: Format,
    /// [`Config::max_ahead`].
    max_ahead: Duration,
    tls: bool,
    tokens: bool,
    /// The address Flight SQL listens on, once it does.
    flight: OnceLock<SocketAddr>,
    /// When the last seal since the server started ended.
    last_seal: Mutex<Option<SystemTime>>,
}

struct Store {
    snapshot: Snapshot,
    archive: Archive,
}

/// What a query reads, taken under the store's lock ([`Db::view`]) and read without it: the
/// archive's index as it was (a clone, which keeps the files it names on disk while it is
/// alive) and the snapshot's points of the tags read.
pub(crate) struct View {
    pub(crate) archive: Archive,
    pub(crate) snapshot: vajradb::snapshot::View,
}

impl Db {
    /// Locks and opens the data directory `c.dir`: catalog, archive, then the snapshot,
    /// replaying its log.
    fn open(c: &Config) -> Result<Db, BoxError> {
        // Held until the server is dropped: no other server or offline command opens the
        // directory.
        let lock = vajradb::lock(&c.dir)?;
        let catalog = Arc::new(RwLock::new(Catalog::open_in(&c.dir, c.unit)?));
        let archive = Archive::open(&c.dir.join("archive"), c.format)?;
        let sealed: Vec<_> = catalog
            .read()
            .unwrap()
            .tags()
            .filter_map(|(tag, _)| Some((tag.to_string(), archive.summaries(tag).last()?.last)))
            .collect();
        let lookup = catalog.clone();
        let snapshot = Snapshot::open(
            &c.dir.join("snapshot"),
            move |tag| lookup.read().unwrap().get(tag),
            sealed,
        )?;
        let store = Store { snapshot, archive };
        let metrics = metrics::Metrics::default();
        metrics.opened(&c.dir.join("archive"));
        metrics.store(&store, true);
        Ok(Db {
            catalog,
            store: Mutex::new(store),
            maintenance: Mutex::new(()),
            #[cfg(test)]
            building: None,
            #[cfg(test)]
            reading: None,
            metrics,
            subscribers: subscribe::Hub::new(),
            running: Running {
                dir: c.dir.clone(),
                seal_every: c.seal_every,
                format: c.format,
                max_ahead: c.max_ahead,
                tls: c.tls.is_some(),
                tokens: c.tokens.is_some(),
                flight: OnceLock::new(),
                last_seal: Mutex::new(None),
            },
            _lock: lock,
        })
    }

    /// A [`View`] of `tags`, holding the store's lock only to copy the archive's index (shared
    /// until it changes) and the tags' unsealed points. Writes, seals and changes go on while
    /// it is read.
    fn view<'a>(&self, tags: impl IntoIterator<Item = &'a str>) -> View {
        let store = self.store.lock().unwrap();
        View {
            archive: store.archive.clone(),
            snapshot: store.snapshot.view(tags),
        }
    }

    fn seal(&self) -> vajradb::file::Result<()> {
        self.seal_store(&mut self.store.lock().unwrap())
    }

    fn seal_store(&self, store: &mut Store) -> vajradb::file::Result<()> {
        let started = Instant::now();
        let Store { snapshot, archive } = store;
        // Merged after the seal, without the store's lock (`Db::merge`).
        let result = snapshot.seal(|blocks| archive.write_unmerged(blocks));
        let dir = self.running.dir.join("archive");
        (self.metrics).ran(&dir, false, result.is_ok(), started.elapsed());
        self.metrics.store(store, true);
        result?;
        *self.running.last_seal.lock().unwrap() = Some(SystemTime::now());
        Ok(())
    }

    /// Deletes `tag` (see docs/design.md, Storage): seals, so its unsealed points leave the
    /// log, hides its history in the archive, forgets its current value, then removes it from
    /// the catalog. `Ok(false)`, changing nothing, if the catalog does not have it. A crash
    /// or error before the end leaves it either as it was or deleted and defined again, empty.
    fn delete(&self, tag: &str) -> vajradb::file::Result<bool> {
        // No change to the archive's files in between: one would rewrite files the record
        // names. The store's lock next, then the catalog's, as the snapshot takes them.
        let _maintenance = self.maintenance.lock().unwrap();
        let mut store = self.store.lock().unwrap();
        if self.catalog.read().unwrap().get(tag).is_none() {
            return Ok(false);
        }
        self.seal_store(&mut store)?;
        store.archive.delete(tag)?;
        store.snapshot.forget(tag)?;
        self.metrics.store(&store, true);
        self.catalog.write().unwrap().remove(tag)
    }

    /// Purges deleted tags' history from disk (see docs/design.md, Storage) a step at a time
    /// ([`Archive::purging`]), and says what it removed. Each step seals first (so late
    /// files are folded in bit for bit), then writes its files without the store's lock and
    /// takes it again only to apply the step (`Db::change`): writes and queries wait for a
    /// seal and the removal of the old files, not for a step's files. Nothing deleted: nothing
    /// changes, not even a seal. A crash or error part way leaves the step it was in finished
    /// or undone, every other tag answering as before; purging again carries on.
    fn purge(&self) -> vajradb::file::Result<Purged> {
        let _maintenance = self.maintenance.lock().unwrap();
        let mut purged = Purged::default();
        loop {
            {
                let mut store = self.store.lock().unwrap();
                if store.archive.deletions()? == 0 {
                    return Ok(purged);
                }
                self.seal_store(&mut store)?;
            }
            let Some(done) = self.change(|archive, codec| archive.purging(codec))? else {
                return Ok(purged);
            };
            purged.files += done.files;
            purged.bytes += done.bytes;
            if !done.tags.is_empty() {
                for tag in done.tags {
                    if !purged.tags.contains(&tag) {
                        purged.tags.push(tag);
                    }
                }
                return Ok(purged);
            }
        }
    }

    /// Merges small data files (see docs/design.md, Storage) once there are enough, as
    /// [`Archive::write`] does before a seal, but after one, without the store's lock
    /// (`Db::change`). Only after a seal that succeeded: its blocks are not delivered again.
    fn merge(&self) -> vajradb::file::Result<()> {
        let _maintenance = self.maintenance.lock().unwrap();
        self.change(|archive, _| archive.merging()).map(drop)
    }

    /// Folds the late files into the data files once there are [`COMPACT_AT`] of them,
    /// without the store's lock (`Db::change`). Run right after a seal, when the snapshot
    /// holds no late points, so answers stay bit for bit.
    fn compact(&self) -> vajradb::file::Result<()> {
        let _maintenance = self.maintenance.lock().unwrap();
        if self.store.lock().unwrap().archive.late_files() < COMPACT_AT {
            return Ok(());
        }
        let started = Instant::now();
        let result = self.change(|archive, codec| archive.compaction(codec));
        let dir = self.running.dir.join("archive");
        (self.metrics).ran(&dir, true, result.is_ok(), started.elapsed());
        result.map(drop)
    }

    /// Makes a change to the archive's files with `prepare` (see [`Change`]): on a clone of
    /// the archive taken under the store's lock, writing the change's files without it, then
    /// switches the new files in under it ([`Archive::switch`]), and, without it again,
    /// removes the old ones once no query reads them ([`vajradb::archive::Removal`]), and
    /// returns what it removed (`None` if `prepare` had nothing to do). Writes, seals and
    /// queries go on meanwhile; seals add files the change leaves alone. `prepare` gets each
    /// tag's codec, read after the clone, so every tag the clone holds is there (a tag
    /// leaves the catalog only by a deletion, which waits for the maintenance lock). Call
    /// with the maintenance lock held. On an error the archive is reopened, which finishes
    /// or undoes the change as a restart would.
    fn change(
        &self,
        prepare: impl FnOnce(
            &Archive,
            &dyn Fn(&str) -> Option<Codec>,
        ) -> vajradb::file::Result<Option<Change>>,
    ) -> vajradb::file::Result<Option<Purged>> {
        let copy = self.store.lock().unwrap().archive.clone();
        let codecs: HashMap<String, Codec> = (self.catalog.read().unwrap().tags())
            .map(|(tag, s)| (tag.to_string(), s.codec))
            .collect();
        let change = prepare(&copy, &|tag| codecs.get(tag).copied());
        drop(copy); // a reader of the old files, which the removal would wait for
        let result = change.and_then(|change| {
            let Some(change) = change else {
                return Ok(None);
            };
            #[cfg(test)]
            if let Some(building) = &self.building {
                building();
            }
            let removal = {
                let mut store = self.store.lock().unwrap();
                let removal = store.archive.switch(change);
                self.metrics.store(&store, true);
                removal
            };
            removal.finish().map(Some)
        });
        if result.is_err() {
            let mut store = self.store.lock().unwrap();
            let _ = store.archive.reopen();
            self.metrics.store(&store, true);
        }
        result
    }
}

/// A server with its data directory open and its HTTP address bound, not yet serving.
pub struct Server {
    config: Config,
    tokens: Option<Arc<auth::Tokens>>,
    tls: Option<RustlsConfig>,
    db: Arc<Db>,
    listener: TcpListener,
    app: Router,
}

impl Server {
    /// Reads the tokens file and the TLS certificate and key, locks and opens the data
    /// directory, and binds the HTTP address, in that order, so a mistake in the security
    /// settings stops it before it opens anything. Fails, with a message for the user, if
    /// any of them fails.
    pub async fn open(c: Config) -> Result<Server, BoxError> {
        let tokens = match &c.tokens {
            Some(path) => Some(Arc::new(auth::Tokens::load(path)?)),
            None => None,
        };
        let tls = match &c.tls {
            Some((cert, key)) => {
                install_provider();
                let config = RustlsConfig::from_pem_file(cert, key).await.map_err(|e| {
                    format!(
                        "TLS certificate {} or key {}: {e}",
                        cert.display(),
                        key.display()
                    )
                })?;
                Some(config)
            }
            None => None,
        };
        let db = Arc::new(Db::open(&c)?);
        let listener = TcpListener::bind(&c.listen)?;
        let local = listener.local_addr()?.ip().is_loopback();
        let subscribe = axum::routing::get(subscribe::subscribe).with_state(db.clone());
        let app = api::router(db.clone(), local).route("/subscribe", subscribe);
        Ok(Server {
            config: c,
            tokens,
            tls,
            db,
            listener,
            app,
        })
    }

    /// The address HTTP is bound to (with `--listen` port 0, the port the system chose).
    pub fn addr(&self) -> SocketAddr {
        self.listener
            .local_addr()
            .expect("a bound listener has an address")
    }

    /// Changes the HTTP router with `f`: it gets the server's routes and returns them with
    /// routes added (`Router::route`, `Router::merge`) and middleware around them
    /// (`Router::layer`, which wraps the routes added before it). The token check stays in
    /// front of all of it: with tokens, a request reaches the caller's routes and middleware
    /// only with a valid token, carrying its [`Role`] and [`Tags`] as extensions, and a
    /// route not named in the docs needs the `read` role. Only the web page's files (`/` and
    /// `/ui/`), added after `f` and outside the token check, need no token. Panics, as axum
    /// does, if a route added overlaps one the server serves; one the page serves (`/`,
    /// `/ui/app.js`, `/ui/style.css`) only when [`Server::serve`] adds the page.
    pub fn with_router(mut self, f: impl FnOnce(Router) -> Router) -> Server {
        self.app = f(self.app);
        self
    }

    /// Serves HTTP (HTTPS with TLS), and Flight SQL if the config asks for it, sealing every
    /// `seal_every`, until Ctrl-C or SIGTERM; then it waits for requests in flight (at most
    /// 30 s) and seals. Prints `listening on ADDR` (and `flight sql listening on ADDR`) to
    /// stdout once it accepts connections, and warnings to stderr. Needs tokio's
    /// multi-threaded runtime: MCP and SQL use `block_in_place`. Panics if the signal handlers
    /// cannot be installed.
    pub async fn serve(self) -> Result<(), BoxError> {
        let Server {
            config: c,
            tokens,
            tls,
            db,
            listener,
            app,
        } = self;
        let sealer = db.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(c.seal_every);
            tick.tick().await; // the first tick is immediate
            // Merging and compaction run apart from the seals, one at a time: a change waits
            // for the queries reading its old files, and the seals go on meanwhile.
            let maintaining = Arc::new(AtomicBool::new(false));
            loop {
                tick.tick().await;
                let db = sealer.clone();
                match tokio::task::spawn_blocking(move || db.seal()).await {
                    Ok(Ok(())) => {}
                    // The points stay in the log, and the next seal tries again.
                    Ok(Err(e)) => {
                        eprintln!("vajradb-server: seal failed: {e}");
                        continue;
                    }
                    Err(e) => {
                        eprintln!("vajradb-server: seal failed: {e}");
                        continue;
                    }
                }
                // Only after a seal that succeeded: its blocks are not delivered again.
                if maintaining.swap(true, Ordering::AcqRel) {
                    continue;
                }
                let (db, maintaining) = (sealer.clone(), maintaining.clone());
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = db.merge().and_then(|()| db.compact()) {
                        // The files stay as they were: small ones merged at the next seal,
                        // late ones merged as they are read.
                        eprintln!("vajradb-server: merge or compaction failed: {e}");
                    }
                    maintaining.store(false, Ordering::Release);
                });
            }
        });

        let addr = listener.local_addr()?;
        let app = match &tokens {
            Some(t) => app.layer(axum::middleware::from_fn_with_state(t.clone(), auth::check)),
            None => app,
        }
        // After the token check: the page holds no data, and asks for a token itself.
        .merge(page::router());
        // On a loopback address, every request must name a loopback host.
        let app = if addr.ip().is_loopback() {
            app.layer(axum::middleware::from_fn(auth::loopback_host))
        } else {
            app
        }
        // Outside the token check, so refused requests are timed too.
        .layer(axum::middleware::from_fn_with_state(
            db.clone(),
            metrics::http,
        ))
        .into_make_service();
        if tokens.is_none() && !addr.ip().is_loopback() {
            eprintln!(
                "vajradb-server: WARNING: listening on {addr} WITHOUT AUTHENTICATION: anyone who \
                 can reach this address can read, write and change tags. Give --tokens (see \
                 docs/user/server.md), or listen on 127.0.0.1."
            );
        }
        if let Some(flight) = &c.flight {
            let (addr, server) =
                sql::listen(flight, db.clone(), tokens.clone(), c.tls.as_ref()).await?;
            let _ = db.running.flight.set(addr);
            if tokens.is_none() && !addr.ip().is_loopback() {
                eprintln!(
                    "vajradb-server: WARNING: serving Flight SQL on {addr} WITHOUT AUTHENTICATION: \
                     anyone who can reach this address can read every tag. Give --tokens, or \
                     serve on 127.0.0.1."
                );
            }
            // Read-only, so it just ends with the process.
            tokio::spawn(async move {
                if let Err(e) = server.await {
                    eprintln!("vajradb-server: Flight SQL: {e}");
                }
            });
            println!("flight sql listening on {addr}");
        }
        let handle = axum_server::Handle::new();
        let stop = handle.clone();
        // Registered before "listening on" is printed, so a stop right after it still seals.
        let stopped = shutdown();
        let subscribed = db.clone();
        tokio::spawn(async move {
            stopped.await;
            // Subscriptions never end on their own: end them, or the stop waits for them.
            subscribed.subscribers.stop();
            stop.graceful_shutdown(Some(DRAIN));
        });
        println!("listening on {addr}");
        match tls {
            Some(tls) => {
                axum_server::from_tcp_rustls(listener, tls)?
                    .handle(handle)
                    .serve(app)
                    .await?
            }
            None => {
                axum_server::from_tcp(listener)?
                    .handle(handle)
                    .serve(app)
                    .await?
            }
        }
        let sealer = db.clone();
        tokio::task::spawn_blocking(move || sealer.seal()).await??;
        Ok(())
    }
}

/// Resolves on Ctrl-C, or SIGTERM (how systemd stops a service). The handlers are installed
/// when this is called, not when the future is first polled, so no signal after the call is
/// missed. Panics if they cannot be installed.
fn shutdown() -> impl Future<Output = ()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
        async move {
            tokio::select! {
                _ = int.recv() => {}
                _ = term.recv() => {}
            }
        }
    }
    #[cfg(not(unix))]
    async {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Makes aws-lc-rs rustls's crypto provider. It is the only one built in; installing it also
/// covers a build where a dependency turns on another one, which would leave rustls without a
/// default.
fn install_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use vajradb::catalog::Settings;
    use vajradb::query::Series;
    use vajradb::snapshot::GOOD;

    /// Every tag's history as a query reads it.
    fn answers(db: &Db) -> Vec<Series> {
        let store = db.store.lock().unwrap();
        ["a", "b"]
            .map(|t| {
                let s = &store.snapshot;
                Series::of(&store.archive, s, t, Codec::Lossless, -1, 1000).unwrap()
            })
            .into()
    }

    /// A compaction and each purge step write their files without the store's lock: while
    /// one is half done (its journal on disk, its new files written, the old ones still
    /// read), a write, a seal and a query are answered, and the change then applies keeping
    /// the files that seal wrote, every query answering as it did before the change.
    #[test]
    fn writes_are_answered_while_files_are_rewritten() {
        let dir = std::env::temp_dir().join(format!("vajradb-server-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = Config {
            dir: dir.clone(),
            ..Config::default()
        };
        let mut db = Db::open(&config).unwrap();
        let (paused, wait) = mpsc::channel();
        let (go, resume) = mpsc::channel::<()>();
        let resume = Mutex::new(resume);
        db.building = Some(Box::new(move || {
            paused.send(()).unwrap();
            resume.lock().unwrap().recv().unwrap();
        }));
        let db = Arc::new(db);
        let lossless = Settings {
            codec: Codec::Lossless,
            dev: 0.0,
            step: 0.0,
            max_gap: 0,
        };
        for tag in ["a", "b"] {
            db.catalog.write().unwrap().set(tag, lossless).unwrap();
        }
        let write = |points: &[(&str, (i64, f64))]| {
            let points: Vec<_> = points.iter().map(|&(t, p)| (t, p, GOOD)).collect();
            db.store.lock().unwrap().snapshot.write(&points).unwrap();
        };
        // A late file per seal, enough to compact.
        for k in 0..COMPACT_AT as i64 {
            for t in k * 10..k * 10 + 10 {
                write(&[("a", (t, t as f64)), ("b", (t, -t as f64))]);
            }
            write(&[("a", (k * 10 + 1, 0.5)), ("b", (k * 10 + 2, 0.25))]);
            db.seal().unwrap();
        }
        let journal = dir.join("archive/compaction");
        // While a change is paused: a write and a late write sealed, and a query, all without
        // waiting; then the change goes on.
        let meanwhile = |t: i64| {
            assert!(journal.exists(), "a change half done");
            assert!(db.store.try_lock().is_ok(), "the store's lock free");
            let late = db.store.lock().unwrap().archive.late_files();
            write(&[("a", (t, 1.0)), ("a", (3, t as f64))]);
            db.seal().unwrap();
            assert_eq!(db.store.lock().unwrap().archive.late_files(), late + 1);
            let before = answers(&db);
            go.send(()).unwrap();
            before
        };

        let compacting = {
            let db = db.clone();
            std::thread::spawn(move || db.compact())
        };
        wait.recv().unwrap();
        let before = meanwhile(500);
        compacting.join().unwrap().unwrap();
        let archive = || Archive::open(&dir.join("archive"), Format::Vortex).unwrap();
        assert_eq!(
            db.store.lock().unwrap().archive.late_files(),
            1,
            "the new one kept"
        );
        assert_eq!(answers(&db), before);
        assert!(!journal.exists());

        // A purge: the late files folded in (b has one), then the files holding b's blocks
        // rewritten, then the record removed.
        write(&[("b", (7, 9.0))]);
        db.delete("b").unwrap();
        db.catalog.write().unwrap().set("b", lossless).unwrap();
        let purging = {
            let db = db.clone();
            std::thread::spawn(move || db.purge())
        };
        // At each pause the step before is applied: answers as before it.
        let (mut steps, mut before) = (0, None);
        while !purging.is_finished() {
            if wait.recv_timeout(Duration::from_millis(10)).is_err() {
                continue;
            }
            steps += 1;
            if let Some(before) = before.take() {
                assert_eq!(answers(&db), before, "step {steps}");
            }
            before = Some(meanwhile(600 + steps));
        }
        let purged = purging.join().unwrap().unwrap();
        assert_eq!(answers(&db), before.unwrap());
        assert_eq!(purged.tags, ["b"]);
        assert!(steps >= 3, "{steps}: fold, rewrite, record");
        assert_eq!(answers(&db), answers_of(&archive(), &db));
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A query holds the store's lock only to take its view: while one is paused after
    /// that, writes and seals are answered, and a compaction is switched in, its old files
    /// kept on disk until the query, answering from them as before, is done.
    #[test]
    fn writes_are_answered_while_a_query_reads() {
        let dir = std::env::temp_dir().join(format!("vajradb-server-view-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = Config {
            dir: dir.clone(),
            ..Config::default()
        };
        let mut db = Db::open(&config).unwrap();
        let (paused, wait) = mpsc::channel();
        let (go, resume) = mpsc::channel::<()>();
        let resume = Mutex::new(resume);
        db.reading = Some(Box::new(move || {
            paused.send(()).unwrap();
            resume.lock().unwrap().recv().unwrap();
        }));
        let db = Arc::new(db);
        let lossless = Settings {
            codec: Codec::Lossless,
            dev: 0.0,
            step: 0.0,
            max_gap: 0,
        };
        for tag in ["a", "b"] {
            db.catalog.write().unwrap().set(tag, lossless).unwrap();
        }
        let write = |points: &[(&str, (i64, f64))]| {
            let points: Vec<_> = points.iter().map(|&(t, p)| (t, p, GOOD)).collect();
            assert!(api::write_points(&db, &Tags::default(), &points).is_ok());
        };
        // A late file per seal, enough to compact.
        for k in 0..COMPACT_AT as i64 {
            for t in k * 10..k * 10 + 10 {
                write(&[("a", (t, t as f64)), ("b", (t, -t as f64))]);
            }
            write(&[("a", (k * 10 + 1, 0.5))]);
            db.seal().unwrap();
        }
        write(&[("a", (900, 9.0)), ("a", (5, 5.5))]); // unsealed, and late
        let before = answers(&db);
        let late_files = || {
            (std::fs::read_dir(dir.join("archive")).unwrap())
                .filter(|e| {
                    e.as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .contains(".late.")
                })
                .count()
        };
        let querying = {
            let db = db.clone();
            std::thread::spawn(move || api::series(&db, "a", -1, 1000).map_err(|e| e.1))
        };
        wait.recv().unwrap();
        assert!(db.store.try_lock().is_ok(), "the store's lock free");
        write(&[("a", (901, 1.0)), ("a", (3, 3.5))]);
        db.seal().unwrap();
        let compacting = {
            let db = db.clone();
            std::thread::spawn(move || db.compact())
        };
        // Switched in: the archive reads the compacted files, the old ones are still there.
        while db.store.lock().unwrap().archive.late_files() > 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !compacting.is_finished(),
            "the old files wait for the query"
        );
        assert!(dir.join("archive/compaction").exists());
        assert_eq!(late_files(), 2 * (COMPACT_AT + 1), "with their summaries");
        write(&[("a", (902, 2.0))]);
        db.seal().unwrap();
        let after = answers(&db);
        go.send(()).unwrap();
        assert_eq!(
            querying.join().unwrap().unwrap(),
            before[0],
            "as from its view"
        );
        compacting.join().unwrap().unwrap();
        assert_eq!(late_files(), 0);
        assert!(!dir.join("archive/compaction").exists());
        assert_eq!(answers(&db), after);
        let archive = Archive::open(&dir.join("archive"), Format::Vortex).unwrap();
        assert_eq!(answers_of(&archive, &db), after);
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A reading more than `--max-ahead` ahead of the clock is refused with its batch, named;
    /// one within it is taken; with the check off, any is.
    #[test]
    fn readings_too_far_ahead_are_refused() {
        let dir = std::env::temp_dir().join(format!("vajradb-server-ahead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lossless = Settings {
            codec: Codec::Lossless,
            dev: 0.0,
            step: 0.0,
            max_gap: 0,
        };
        let now = api::since_epoch(SystemTime::now(), Unit::Milliseconds);
        let (minute, day) = (60_000, 86_400_000);
        for (max_ahead, refused) in [(600, true), (0, false)] {
            let config = Config {
                dir: dir.clone(),
                max_ahead: Duration::from_secs(max_ahead),
                ..Config::default()
            };
            let db = Db::open(&config).unwrap();
            db.catalog.write().unwrap().set("a", lossless).unwrap();
            let tags = Tags::default();
            let batch = [("a", (now, 1.0), GOOD), ("a", (now + day, 2.0), GOOD)];
            match api::write_points(&db, &tags, &batch) {
                Err(e) => {
                    assert!(refused, "{}", e.1);
                    assert!(e.1.contains(&format!("a at {}", now + day)), "{}", e.1);
                    let status = axum::response::IntoResponse::into_response(e).status();
                    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
                    let store = db.store.lock().unwrap();
                    assert!(store.snapshot.current("a").is_none(), "none of the batch");
                }
                Ok(()) => assert!(!refused),
            }
            let near = [("a", (now + minute, 3.0), GOOD)];
            assert!(api::write_points(&db, &tags, &near).is_ok());
            drop(db);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// [`answers`] from `archive` in place of the server's, with its snapshot.
    fn answers_of(archive: &Archive, db: &Db) -> Vec<Series> {
        let store = db.store.lock().unwrap();
        ["a", "b"]
            .map(|t| Series::of(archive, &store.snapshot, t, Codec::Lossless, -1, 1000).unwrap())
            .into()
    }
}
