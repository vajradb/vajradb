//! A connector's health as tags: every interval, its counts, its buffer, its sources' state and
//! its process's CPU and memory as readings under `_vajradb/connector/<name>/`, appended to the
//! [`Buffer`] like any reading, so health from an outage reaches the server once it is back.

use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::{Buffer, Counts, Reading};

/// The path every connector's health tags are under, followed by the connector's name.
pub const ROOT: &str = "_vajradb/connector/";

/// OPC UA's `BadNotConnected`: a source not connected, for no reason known.
pub const BAD_NOT_CONNECTED: u32 = 0x808A_0000;

/// How often [`health`] checks for a stop while it waits.
const POLL: Duration = Duration::from_millis(100);

/// The name a connector goes by when not given one: `program@host`, the host's name from the
/// system (on Linux) or the `HOSTNAME` or `COMPUTERNAME` variable, else `localhost`. The same
/// on every start, so a connector's health tags stay the same tags.
pub fn default_name(program: &str) -> String {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .map(|h| h.trim().to_string())
        .filter(|h| check_name(h).is_ok())
        .unwrap_or_else(|| "localhost".into());
    format!("{program}@{host}")
}

/// An error unless `name` can name a connector in its health tags: not empty, without `/` (it
/// is one level of the path) and without control characters (which no tag may hold).
pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains('/') || name.chars().any(char::is_control) {
        return Err(format!(
            "{name:?} cannot name a connector: it must not be empty or hold / or control \
             characters"
        ));
    }
    Ok(())
}

/// Appends the connector's health readings (see `readings`) to `buffer` and syncs it, now and
/// then every `every`, until `stop`. A full buffer drops them, uncounted. Returns an error only
/// if the buffer fails.
pub fn health(
    buffer: &Mutex<Buffer>,
    counts: &Counts,
    name: &str,
    every: Duration,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut next = Instant::now();
    while !stop.load(Relaxed) {
        let now = Instant::now();
        if now < next {
            std::thread::sleep(POLL.min(next - now));
            continue;
        }
        next += every;
        let mut b = buffer.lock().unwrap();
        let readings = readings(&mut b, counts, name, now_ms())?;
        if b.append(&readings)? {
            b.sync()?;
        }
    }
    Ok(())
}

/// The health readings at time `t` (milliseconds since the epoch) of connector `name`, every
/// one at `t` and Good unless said otherwise, under `_vajradb/connector/<name>/`:
/// `readings/received`, `sent`, `dropped`, `skipped`, `rejected`, `refused` and `unreadable` (running
/// totals since the connector started), `buffer/readings` and `buffer/bytes` (not yet taken by
/// the server), `buffer/oldest_age_seconds` (`t` less the time of the oldest reading not taken,
/// 0 if none), `last_send_time` (when the server last took a batch, in seconds since the epoch;
/// left out before the first), `process/cpu_seconds` and `process/resident_memory_bytes` (on
/// Linux only), and `<source>/connected` for each of the connector's sources, 1 while
/// connected, else 0 with the source's Bad code as quality.
fn readings(buffer: &mut Buffer, counts: &Counts, name: &str, t: i64) -> io::Result<Vec<Reading>> {
    let mut out = vec![];
    let mut add = |tag: &str, v: f64, q: u32| {
        out.push(Reading {
            tag: format!("{ROOT}{name}/{tag}"),
            t,
            v,
            q,
        })
    };
    let n = |a: &AtomicU64| a.load(Relaxed) as f64;
    add("readings/received", n(&counts.received), 0);
    add("readings/sent", n(&counts.sent), 0);
    add("readings/dropped", n(&counts.dropped), 0);
    add("readings/skipped", n(&counts.not_in_catalog), 0);
    add("readings/rejected", n(&counts.rejected), 0);
    add("readings/refused", n(&counts.refused), 0);
    add("readings/unreadable", n(&counts.unreadable), 0);
    add("buffer/readings", buffer.unread() as f64, 0);
    add("buffer/bytes", buffer.bytes() as f64, 0);
    let age = buffer.oldest()?.map_or(0, |oldest| (t - oldest).max(0));
    add("buffer/oldest_age_seconds", age as f64 / 1000.0, 0);
    let sent = counts.last_sent.load(Relaxed);
    if sent > 0 {
        add("last_send_time", sent as f64 / 1000.0, 0);
    }
    if let Some((cpu, memory)) = process() {
        add("process/cpu_seconds", cpu, 0);
        add("process/resident_memory_bytes", memory, 0);
    }
    for (source, &q) in counts.sources.lock().unwrap().iter() {
        add(
            &format!("{source}/connected"),
            f64::from(u8::from(q == 0)),
            q,
        );
    }
    Ok(out)
}

/// The process's CPU time (user and system) in seconds and resident memory in bytes, from
/// `/proc/self/stat`, as the server's metrics read them; `None` if it cannot be read.
#[cfg(target_os = "linux")]
fn process() -> Option<(f64, f64)> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // The fields after the command, which is in parentheses and may hold anything: the 3rd
    // field of proc(5)'s list is at 0.
    let (_, rest) = stat.rsplit_once(')')?;
    let f: Vec<f64> = rest
        .split_whitespace()
        .map(|x| x.parse().unwrap_or(f64::NAN))
        .collect();
    let field = |n: usize| f.get(n - 3).copied().filter(|x| x.is_finite());
    let ticks = rustix::param::clock_ticks_per_second() as f64;
    let page = rustix::param::page_size() as f64;
    Some(((field(14)? + field(15)?) / ticks, field(24)? * page))
}

#[cfg(not(target_os = "linux"))]
fn process() -> Option<(f64, f64)> {
    None
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn health_readings_name_the_connector_and_say_what_it_holds() {
        let dir =
            std::env::temp_dir().join(format!("vajradb-connect-health-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut buffer = Buffer::open(&dir, 1 << 20).unwrap();
        let r = |t| Reading {
            tag: "a".into(),
            t,
            v: 1.0,
            q: 0,
        };
        buffer.append(&[r(1_000), r(2_000)]).unwrap();
        let counts = Counts::default();
        counts.received.store(2, Relaxed);
        counts.refused.store(1, Relaxed);
        counts.source("broker", 0);
        counts.source("device/pump1", 0x8005_0000);
        let all = readings(&mut buffer, &counts, "c1", 61_000).unwrap();
        let got: HashMap<_, _> = all
            .iter()
            .map(|r| {
                (
                    r.tag.strip_prefix("_vajradb/connector/c1/").unwrap(),
                    (r.v, r.q),
                )
            })
            .collect();
        assert!(all.iter().all(|r| r.t == 61_000));
        assert_eq!(got["readings/received"], (2.0, 0));
        assert_eq!(got["readings/sent"], (0.0, 0));
        assert_eq!(got["readings/refused"], (1.0, 0));
        assert_eq!(got["buffer/readings"], (2.0, 0));
        assert_eq!(got["buffer/bytes"], (buffer.bytes() as f64, 0));
        assert_eq!(got["buffer/oldest_age_seconds"], (60.0, 0));
        assert!(!got.contains_key("last_send_time"), "nothing sent yet");
        assert_eq!(got["broker/connected"], (1.0, 0));
        assert_eq!(got["device/pump1/connected"], (0.0, 0x8005_0000));
        if cfg!(target_os = "linux") {
            assert!(got["process/cpu_seconds"].0 >= 0.0);
            assert!(got["process/resident_memory_bytes"].0 > 1e6);
        }
        counts.last_sent.store(90_500, Relaxed);
        let (_, mark) = buffer.peek(10).unwrap();
        buffer.ack(mark).unwrap();
        let all = readings(&mut buffer, &counts, "c1", 91_000).unwrap();
        let get = |tag: &str| all.iter().find(|r| r.tag.ends_with(tag)).unwrap().v;
        assert_eq!(get("/last_send_time"), 90.5);
        assert_eq!(get("/buffer/readings"), 0.0);
        assert_eq!(get("/buffer/oldest_age_seconds"), 0.0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_name_is_one_level_of_a_path() {
        assert!(check_name("line1-gw").is_ok());
        assert!(check_name("").is_err());
        assert!(check_name("a/b").is_err());
        assert!(check_name("a\tb").is_err());
        let name = default_name("vajradb-mqtt");
        assert!(
            name.starts_with("vajradb-mqtt@") && check_name(&name).is_ok(),
            "{name}"
        );
    }
}
