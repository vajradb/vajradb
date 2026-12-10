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
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime};

use axum::Router;
use axum_server::tls_rustls::RustlsConfig;
use vajradb::archive::{Archive, Purged};
use vajradb::catalog::{Catalog, Codec, Unit};
use vajradb::file::Format;
use vajradb::snapshot::Snapshot;

mod api;
mod auth;
mod mcp;
mod metrics;
mod page;
mod sql;

pub use auth::{Role, Tags};

/// An error starting or running the server, as the binary prints it.
pub type BoxError = Box<dyn Error + Send + Sync>;

/// The command-line usage, as `--help` prints it.
pub const USAGE: &str = "usage: vajradb-server [--dir DIR] [--listen ADDR] [--seal-every SECONDS] \
[--format vortex|parquet] [--unit s|ms|us|ns] [--tokens FILE] [--tls-cert FILE --tls-key FILE] [--flight ADDR] \
[--threads N]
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
                and queries run on extra threads started as needed, which end when idle";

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
/// settings up in it while writing.
struct Db {
    catalog: Arc<RwLock<Catalog>>,
    // ponytail: one lock over snapshot and archive, so a long query holds up writes; split
    // it (queries read the archive's immutable files without it) when that shows.
    store: Mutex<Store>,
    running: Running,
    metrics: metrics::Metrics,
    /// The data directory's lock, held while the server is.
    _lock: std::fs::File,
}

/// How the server runs, for `GET /server` and MCP's `server` tool. `dir` is never answered.
struct Running {
    dir: PathBuf,
    seal_every: Duration,
    format: Format,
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
            metrics,
            running: Running {
                dir: c.dir.clone(),
                seal_every: c.seal_every,
                format: c.format,
                tls: c.tls.is_some(),
                tokens: c.tokens.is_some(),
                flight: OnceLock::new(),
                last_seal: Mutex::new(None),
            },
            _lock: lock,
        })
    }

    fn seal(&self) -> vajradb::file::Result<()> {
        self.seal_store(&mut self.store.lock().unwrap())
    }

    fn seal_store(&self, store: &mut Store) -> vajradb::file::Result<()> {
        let started = Instant::now();
        let Store { snapshot, archive } = store;
        let result = snapshot.seal(|blocks| archive.write(blocks));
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
        // The store's lock first, then the catalog's, as the snapshot takes them.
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
    /// ([`Archive::purge_step`]), and says what it removed. The store's lock is taken for one
    /// step at once, with a seal before it (so late files are folded in bit for bit): writes
    /// and queries wait at most one step, the late files folded in, one group of files
    /// rewritten, or the record removed. Nothing deleted: nothing changes, not even a seal. A
    /// crash or error part way leaves the step it was in finished or undone, every other tag
    /// answering as before; purging again carries on.
    fn purge(&self) -> vajradb::file::Result<Purged> {
        let mut purged = Purged::default();
        loop {
            // Codecs first: the store's lock is never held while waiting for the catalog's.
            let codecs: HashMap<String, Codec> = (self.catalog.read().unwrap().tags())
                .map(|(tag, s)| (tag.to_string(), s.codec))
                .collect();
            let mut store = self.store.lock().unwrap();
            if store.archive.deletions()? == 0 {
                return Ok(purged);
            }
            self.seal_store(&mut store)?;
            if (store.archive).purge_step(|tag| codecs.get(tag).copied(), &mut purged)? {
                return Ok(purged);
            }
        }
    }

    /// Folds the late files into the data files once there are [`COMPACT_AT`] of them. Run
    /// right after a seal, when the snapshot holds no late points, so answers stay bit for bit.
    fn compact(&self) -> vajradb::file::Result<()> {
        // Codecs first: the store's lock is never held while waiting for the catalog's.
        let codecs: HashMap<String, Codec> = (self.catalog.read().unwrap().tags())
            .map(|(tag, s)| (tag.to_string(), s.codec))
            .collect();
        let mut store = self.store.lock().unwrap();
        if store.archive.late_files() < COMPACT_AT {
            return Ok(());
        }
        let started = Instant::now();
        let result = store.archive.compact(|tag| codecs.get(tag).copied());
        let dir = self.running.dir.join("archive");
        (self.metrics).ran(&dir, true, result.is_ok(), started.elapsed());
        self.metrics.store(&store, true);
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
        let app = api::router(db.clone(), local);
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
            loop {
                tick.tick().await;
                let db = sealer.clone();
                match tokio::task::spawn_blocking(move || db.seal().map(|()| db.compact())).await {
                    Ok(Ok(Ok(()))) => {}
                    // The late files stay, and are merged as they are read.
                    Ok(Ok(Err(e))) => eprintln!("vajradb-server: compaction failed: {e}"),
                    // The points stay in the log, and the next seal tries again.
                    Ok(Err(e)) => eprintln!("vajradb-server: seal failed: {e}"),
                    Err(e) => eprintln!("vajradb-server: seal failed: {e}"),
                }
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
        tokio::spawn(async move {
            stopped.await;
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
