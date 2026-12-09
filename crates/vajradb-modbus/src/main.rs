//! `vajradb-modbus`: the Modbus connector. It polls the devices in its register map, over
//! Modbus TCP or Modbus RTU on a serial line, and sends their values to a `vajradb-server` in
//! batches. Readings of tags not in the server's catalog are skipped and reported, never
//! created.
//!
//! Each link (a TCP address or a serial line) has a task that polls its devices in turn, each
//! at its own interval, reading neighbouring registers in one request. A value read is Good; a
//! device that does not answer gives each of its tags one Bad reading, and the next answer
//! Good ones again. Each poll's readings go to an on-disk buffer (`vajradb_connect::Buffer`),
//! synced in groups; a sender thread drains the buffer to the server. On SIGTERM or Ctrl-C it
//! stops polling, syncs and exits 0; the buffer keeps whatever the server has not taken yet for
//! the next start. On SIGHUP it rereads the map and starts polling it afresh.
//!
//! Usage: see `USAGE`, and the user guide (docs/user/modbus.md).

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_modbus::client::{Context, Reader, rtu, tcp};
use tokio_modbus::prelude::{Slave, SlaveContext};
use vajradb_connect::{Buffer, Counts, Reading};
use vajradb_modbus::{BAD_EXCEPTION, BAD_NO_ANSWER, Device, Kind, Link, Map, Read};

const USAGE: &str = "usage: vajradb-modbus --map FILE [--server URL] [--timeout-ms MS] \
[--buffer DIR] [--buffer-mb MB] [--batch-size N] [--batch-ms MS] [--server-ca FILE] \
[--token-file FILE]
  --map          register map: its devices, and one tag per line (required)
  --server       VajraDB server to send to, http:// or https:// (default: http://127.0.0.1:8650)
  --server-ca    PEM file of the CA certificates to trust for an https:// server (default:
                 the public CAs)
  --token-file   file holding the server's API token (default: the VAJRADB_TOKEN variable)
  --timeout-ms   longest a device may take to connect or answer a read (default: 1000)
  --buffer       directory of the on-disk buffer, one per connector (default: vajradb-modbus-buffer)
  --buffer-mb    largest the buffer grows while the server is unreachable (default: 1024)
  --batch-size   readings per request to the server (default: 1000)
  --batch-ms     longest a reading waits before it is sent, in milliseconds (default: 1000)
On SIGHUP it rereads the map.";

/// The environment variable the server's token is read from when no file is given.
const TOKEN_VAR: &str = "VAJRADB_TOKEN";
/// Most polls taken from the channel before one sync.
const GROUP: usize = 4096;
/// How often the receiver checks for a stop while no poll comes.
const POLL: Duration = Duration::from_millis(100);

struct Config {
    map: PathBuf,
    server: String,
    timeout: Duration,
    buffer: PathBuf,
    buffer_max: u64,
    batch_size: usize,
    batch_wait: Duration,
    server_ca: Option<PathBuf>,
    token_file: Option<PathBuf>,
}

fn config() -> Result<Config, String> {
    let mut c = Config {
        map: PathBuf::new(),
        server: "http://127.0.0.1:8650".into(),
        timeout: Duration::from_secs(1),
        buffer: "vajradb-modbus-buffer".into(),
        buffer_max: 1024 << 20,
        batch_size: 1000,
        batch_wait: Duration::from_secs(1),
        server_ca: None,
        token_file: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        let number = |s: String| s.parse::<u64>().map_err(|e| format!("{arg}: {e}"));
        match arg.as_str() {
            "--map" => c.map = value()?.into(),
            "--server" => c.server = value()?,
            "--timeout-ms" => c.timeout = Duration::from_millis(number(value()?)?.max(1)),
            "--buffer" => c.buffer = value()?.into(),
            "--buffer-mb" => c.buffer_max = number(value()?)?.max(1) << 20,
            "--batch-size" => c.batch_size = number(value()?)?.max(1) as usize,
            "--batch-ms" => c.batch_wait = Duration::from_millis(number(value()?)?),
            "--server-ca" => c.server_ca = Some(value()?.into()),
            "--token-file" => c.token_file = Some(value()?.into()),
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            _ => return Err(format!("unknown argument {arg:?}\n{USAGE}")),
        }
    }
    if c.map.as_os_str().is_empty() {
        return Err(format!("--map is required\n{USAGE}"));
    }
    Ok(c)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => {
            eprintln!("stopped; the buffer holds what the server has not taken");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn read_map(path: &Path) -> Result<Map, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("reading: {e}"))?;
    vajradb_modbus::map(&text)
}

fn run() -> Result<(), String> {
    let c = config()?;
    let map = read_map(&c.map).map_err(|e| format!("{}: {e}", c.map.display()))?;
    let client = vajradb_connect::secret(TOKEN_VAR, c.token_file.as_deref())
        .and_then(|token| {
            vajradb_connect::Client::secured(&c.server, token, c.server_ca.as_deref())
        })
        .map_err(|e| format!("server {}: {e}", c.server))?;
    let buffer = Buffer::open(&c.buffer, c.buffer_max)
        .map_err(|e| format!("opening the buffer {}: {e}", c.buffer.display()))?;
    if buffer.bytes() > 0 {
        eprintln!(
            "the buffer holds {} bytes from before: sending them first",
            buffer.bytes()
        );
    }
    let buffer = Mutex::new(buffer);
    let counts = Arc::new(Counts::default());
    let stop = Arc::new(AtomicBool::new(false));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    rt.spawn(stop_on_signal(stop.clone()));
    let (tx, rx) = std::sync::mpsc::channel();
    println!(
        "polling {} tags on {} devices",
        map.tags(),
        map.devices.len()
    );
    let polling = Polling {
        tx,
        timeout: c.timeout,
        counts: counts.clone(),
    };
    rt.spawn(supervise(map, c.map.clone(), polling));

    let result = std::thread::scope(|s| {
        let sender = s.spawn(|| {
            let unreadable = "values not finite";
            let (size, wait) = (c.batch_size, c.batch_wait);
            let sent =
                vajradb_connect::send(&buffer, client, size, wait, &counts, &stop, unreadable);
            if let Err(e) = sent {
                eprintln!("buffer {}: {e}", c.buffer.display());
                std::process::exit(1);
            }
        });
        let result = receive(&rx, &buffer, &counts, &stop, c.buffer_max);
        stop.store(true, Relaxed);
        sender.thread().unpark();
        result
    });
    // Polls not taken are dropped with the runtime: nothing was acknowledged for them.
    rt.shutdown_background();
    result.map_err(|e| format!("buffer {}: {e}", c.buffer.display()))
}

/// Resolves on Ctrl-C, or SIGTERM (how systemd stops a service), after setting `stop`.
async fn stop_on_signal(stop: Arc<AtomicBool>) {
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
    stop.store(true, Relaxed);
}

/// What every link's task shares: where its readings go, how long a device may take, and the
/// counts.
#[derive(Clone)]
struct Polling {
    tx: Sender<Vec<Reading>>,
    timeout: Duration,
    counts: Arc<Counts>,
}

/// Polls `map` for as long as the connector runs, a task per link. On SIGHUP it rereads the
/// map from `path`: if it parses, every link's task is stopped (closing its connection) and
/// the new map polled from scratch; if not, the reason is logged and the map kept as it was.
async fn supervise(map: Map, path: PathBuf, polling: Polling) {
    let mut tasks = start(map, &polling);
    let mut hangup = hangups();
    while hangup.recv().await.is_some() {
        let map = match read_map(&path) {
            Ok(map) => map,
            Err(e) => {
                eprintln!(
                    "reloading {}: {e}; keeping the map as it was",
                    path.display()
                );
                continue;
            }
        };
        for t in &tasks {
            t.abort();
        }
        // Wait until each is gone, so its serial port is closed before it is opened again.
        for t in tasks {
            let _ = t.await;
        }
        eprintln!(
            "reloaded {}: {} tags on {} devices",
            path.display(),
            map.tags(),
            map.devices.len()
        );
        tasks = start(map, &polling);
    }
}

/// Spawns a task per link of `map`, polling its devices that have tags.
fn start(mut map: Map, polling: &Polling) -> Vec<JoinHandle<()>> {
    let mut links: Vec<(Link, Vec<Polled>)> = vec![];
    for device in map.devices {
        let points = map.points.remove(&device.name).unwrap_or_default();
        if points.is_empty() {
            continue;
        }
        let polled = Polled {
            reads: vajradb_modbus::group(points),
            device,
            down: false,
            bad: HashMap::new(),
            unreadable: HashSet::new(),
        };
        match links.iter_mut().find(|(l, _)| *l == polled.device.link) {
            Some((_, devices)) => devices.push(polled),
            None => links.push((polled.device.link.clone(), vec![polled])),
        }
    }
    links
        .into_iter()
        .map(|(link, devices)| tokio::spawn(poll_link(link, devices, polling.clone())))
        .collect()
}

/// A receiver of SIGHUPs: `recv` resolves on each. Never resolves where there are no signals.
fn hangups() -> tokio::sync::mpsc::UnboundedReceiver<()> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    #[cfg(unix)]
    tokio::spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let mut hup = signal(SignalKind::hangup()).expect("SIGHUP handler");
        while hup.recv().await.is_some() && tx.send(()).is_ok() {}
    });
    #[cfg(not(unix))]
    std::mem::forget(tx);
    rx
}

/// A device being polled, and what has been logged and stored about it.
struct Polled {
    device: Device,
    reads: Vec<Read>,
    /// Whether its last poll got no answer (logged once).
    down: bool,
    /// Tags whose last reading was Bad, with its quality, so a Bad reading is stored once per
    /// stretch (and again only if the reason changes).
    bad: HashMap<String, u32>,
    /// Tags with a value not finite logged already.
    unreadable: HashSet<String>,
}

/// Polls the devices on `link` forever, each every interval from when it was first due
/// (skipping polls it is too late for), one at a time, as a serial line needs. The connection
/// is made when a poll needs it, and dropped when a device does not answer, so the next poll
/// connects afresh.
async fn poll_link(link: Link, mut devices: Vec<Polled>, p: Polling) {
    let mut ctx: Option<Context> = None;
    let mut due = vec![Instant::now(); devices.len()];
    loop {
        let (i, at) = due
            .iter()
            .copied()
            .enumerate()
            .min_by_key(|&(_, t)| t)
            .expect("a link has devices");
        tokio::time::sleep_until(at).await;
        let d = &mut devices[i];
        let mut next = at + d.device.interval;
        let now = Instant::now();
        while next <= now {
            next += d.device.interval;
        }
        due[i] = next;
        let readings = poll(&mut ctx, &link, d, &p).await;
        // Fails only while stopping, when nothing more is taken.
        if !readings.is_empty() && p.tx.send(readings).is_err() {
            return;
        }
    }
}

/// One poll of device `d`: its readings, every one at the time the poll started.
async fn poll(ctx: &mut Option<Context>, link: &Link, d: &mut Polled, p: &Polling) -> Vec<Reading> {
    let t = now_ms();
    let mut out = vec![];
    if ctx.is_none() {
        match tokio::time::timeout(p.timeout, connect(link)).await {
            Ok(Ok(c)) => *ctx = Some(c),
            Ok(Err(e)) => {
                no_answer(d, t, &format!("connecting: {e}"), &mut out);
                return out;
            }
            Err(_) => {
                no_answer(d, t, "connecting: timed out", &mut out);
                return out;
            }
        }
    }
    let c = ctx.as_mut().expect("connected");
    c.set_slave(Slave(d.device.unit));
    for r in &d.reads {
        let answer = match tokio::time::timeout(p.timeout, read(c, r)).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(e)) => {
                *ctx = None;
                no_answer(d, t, &e.to_string(), &mut out);
                return out;
            }
            Err(_) => {
                *ctx = None;
                no_answer(d, t, "timed out", &mut out);
                return out;
            }
        };
        if d.down {
            eprintln!("device {}: answering again", d.device.name);
            d.down = false;
        }
        let words = match answer {
            Ok(words) => words,
            Err(exception) => {
                let mut first = true;
                for point in &r.points {
                    if d.bad.insert(point.tag.clone(), BAD_EXCEPTION) != Some(BAD_EXCEPTION) {
                        if first {
                            eprintln!(
                                "device {}: {:?} {} to {} refused ({exception}); its tags are Bad \
                                 until it reads",
                                d.device.name,
                                r.kind,
                                r.start,
                                u32::from(r.start) + u32::from(r.count) - 1
                            );
                            first = false;
                        }
                        out.push(bad(&point.tag, t, BAD_EXCEPTION));
                    }
                }
                continue;
            }
        };
        for point in &r.points {
            match point.value(r.start, &words) {
                Some(v) => {
                    d.bad.remove(&point.tag);
                    out.push(Reading {
                        tag: point.tag.clone(),
                        t,
                        v,
                        q: 0,
                    });
                }
                None => {
                    p.counts.unreadable.fetch_add(1, Relaxed);
                    if d.unreadable.insert(point.tag.clone()) {
                        eprintln!(
                            "skipping values of tag {:?} that are not finite (a NaN float, say)",
                            point.tag
                        );
                    }
                }
            }
        }
    }
    out
}

/// Marks device `d` down after `why`: logs it once, and gives each of its tags a Bad reading
/// at `t`, unless its last one already said the device did not answer.
fn no_answer(d: &mut Polled, t: i64, why: &str, out: &mut Vec<Reading>) {
    if !d.down {
        eprintln!(
            "device {}: no answer ({why}); its tags are Bad until it answers",
            d.device.name
        );
        d.down = true;
    }
    for r in &d.reads {
        for point in &r.points {
            if d.bad.insert(point.tag.clone(), BAD_NO_ANSWER) != Some(BAD_NO_ANSWER) {
                out.push(bad(&point.tag, t, BAD_NO_ANSWER));
            }
        }
    }
}

fn bad(tag: &str, t: i64, q: u32) -> Reading {
    Reading {
        tag: tag.to_string(),
        t,
        v: 0.0,
        q,
    }
}

/// Opens a connection on `link`.
async fn connect(link: &Link) -> io::Result<Context> {
    match link {
        Link::Tcp(addr) => {
            let stream = tokio::net::TcpStream::connect(addr.as_str()).await?;
            stream.set_nodelay(true)?;
            Ok(tcp::attach(stream))
        }
        Link::Rtu {
            path,
            baud,
            parity,
            stop,
        } => {
            use tokio_serial::{DataBits, Parity, StopBits};
            let parity = match parity {
                'E' => Parity::Even,
                'O' => Parity::Odd,
                _ => Parity::None,
            };
            let stop = if *stop == 2 {
                StopBits::Two
            } else {
                StopBits::One
            };
            let builder = tokio_serial::new(path, *baud)
                .data_bits(DataBits::Eight)
                .parity(parity)
                .stop_bits(stop);
            Ok(rtu::attach(tokio_serial::SerialStream::open(&builder)?))
        }
    }
}

/// Sends read `r`: the registers, or the bits as 0 and 1; or the device's exception.
async fn read(
    c: &mut Context,
    r: &Read,
) -> Result<Result<Vec<u16>, tokio_modbus::ExceptionCode>, tokio_modbus::Error> {
    let bits = |b: Vec<bool>| b.into_iter().map(u16::from).collect();
    Ok(match r.kind {
        Kind::Coil => c.read_coils(r.start, r.count).await?.map(bits),
        Kind::Discrete => c.read_discrete_inputs(r.start, r.count).await?.map(bits),
        Kind::Input => c.read_input_registers(r.start, r.count).await?,
        Kind::Holding => c.read_holding_registers(r.start, r.count).await?,
    })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Appends the polls from `rx` to the buffer, syncing once per group, until `stop`. Returns an
/// error only if the buffer fails.
fn receive(
    rx: &Receiver<Vec<Reading>>,
    buffer: &Mutex<Buffer>,
    counts: &Counts,
    stop: &AtomicBool,
    buffer_max: u64,
) -> io::Result<()> {
    let mut full = false;
    while !stop.load(Relaxed) {
        let first = match rx.recv_timeout(POLL) {
            Ok(first) => first,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                std::thread::sleep(POLL);
                continue;
            }
        };
        let readings: Vec<Reading> = std::iter::once(first)
            .chain(rx.try_iter().take(GROUP))
            .flatten()
            .collect();
        let n = readings.len() as u64;
        let mut b = buffer.lock().unwrap();
        if b.append(&readings)? {
            b.sync()?;
            counts.received.fetch_add(n, Relaxed);
            if full {
                eprintln!("the buffer has room again");
                full = false;
            }
        } else {
            counts.dropped.fetch_add(n, Relaxed);
            if !full {
                eprintln!(
                    "BUFFER FULL ({} MB): dropping new readings until the server takes some",
                    buffer_max >> 20
                );
                full = true;
            }
        }
    }
    Ok(())
}
