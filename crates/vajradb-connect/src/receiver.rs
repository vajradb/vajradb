//! The receive side every connector runs: readings appended to the [`Buffer`] in synced
//! groups, and what a full buffer drops counted and logged.

use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use crate::{Buffer, Counts, Reading};

/// Most messages taken from the channel before one sync.
const GROUP: usize = 4096;
/// How often [`receive`] checks for a stop while nothing comes.
const POLL: Duration = Duration::from_millis(100);

/// Takes the messages from `rx` in groups (those ready, up to a few thousand), turns each
/// group into readings with `readings` and [`append`]s them to `buffer`, syncing once per
/// group, until `stop`. When it returns `Ok`, every reading it appended is synced. A channel
/// whose senders are gone is waited on until `stop`. Returns an error only if the buffer fails.
pub fn receive<T>(
    rx: &Receiver<T>,
    buffer: &Mutex<Buffer>,
    counts: &Counts,
    stop: &AtomicBool,
    mut readings: impl FnMut(Vec<T>) -> Vec<Reading>,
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
        let group = std::iter::once(first).chain(rx.try_iter().take(GROUP));
        let readings = readings(group.collect());
        if readings.is_empty() {
            continue;
        }
        let mut b = buffer.lock().unwrap();
        append(&mut b, &readings, counts, &mut full)?;
        b.sync()?;
    }
    Ok(())
}

/// Appends `readings` to `buffer` as one record, not synced, and counts them received; or, if
/// the buffer has no room for them, drops them and counts them dropped. `full` is the caller's,
/// kept across calls: it logs once when the buffer fills and once when it has room again.
/// Returns an error only if the buffer fails.
pub fn append(
    buffer: &mut Buffer,
    readings: &[Reading],
    counts: &Counts,
    full: &mut bool,
) -> io::Result<()> {
    let n = readings.len() as u64;
    if buffer.append(readings)? {
        counts.received.fetch_add(n, Relaxed);
        if *full {
            eprintln!("the buffer has room again");
            *full = false;
        }
    } else {
        counts.dropped.fetch_add(n, Relaxed);
        if !*full {
            eprintln!(
                "BUFFER FULL ({} MB): dropping new readings until the server takes some",
                buffer.max >> 20
            );
            *full = true;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_buffer_drops_and_counts_until_it_has_room() {
        let dir =
            std::env::temp_dir().join(format!("vajradb-connect-append-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut buffer = Buffer::open(&dir, 100).unwrap();
        let counts = Counts::default();
        let mut full = false;
        let r = |t| Reading {
            tag: "a".into(),
            t,
            v: 1.0,
            q: 0,
        };
        append(&mut buffer, &[r(1), r(2)], &counts, &mut full).unwrap();
        assert!(!full);
        append(&mut buffer, &[r(3), r(4), r(5)], &counts, &mut full).unwrap();
        assert!(full);
        assert_eq!(counts.received.load(Relaxed), 2);
        assert_eq!(counts.dropped.load(Relaxed), 3);
        // A smaller record still fits.
        append(&mut buffer, &[r(6)], &counts, &mut full).unwrap();
        assert!(!full);
        assert_eq!(counts.received.load(Relaxed), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
