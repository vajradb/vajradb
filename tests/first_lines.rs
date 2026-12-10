//! Waiting for a started program's first lines, for the tests of every crate that starts one
//! (each includes this file with `#[path]`, so there is one copy and no test-support crate).

use std::io::{BufRead, BufReader, Read};
use std::process::Child;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long a program gets to print its first lines; a stalled start fails rather than hangs.
const DEADLINE: Duration = Duration::from_secs(30);

/// Returns the first `n` lines `child` prints on stdout, trimmed, waiting at most 30 s for
/// them. The rest of its stdout is read and dropped on a thread, so it can keep printing.
///
/// Panics if `child`'s stdout is not piped, or with [`try_first_lines`]'s error if the lines
/// do not come.
#[allow(dead_code)] // A test may use try_first_lines alone.
pub fn first_lines(child: &mut Child, n: usize) -> Vec<String> {
    try_first_lines(child, n).unwrap_or_else(|e| panic!("{e}"))
}

/// [`first_lines`], but if the lines do not come in time or stdout ends first, kills `child`
/// and returns an error carrying the lines read so far, how `child` ended (its exit code or
/// signal, or that it was still running) and, if it is piped, its stderr. `child`'s stderr is
/// left alone otherwise: a caller that pipes it reads it, or [`drain_stderr`]s it, after.
///
/// Panics if `child`'s stdout is not piped.
pub fn try_first_lines(child: &mut Child, n: usize) -> Result<Vec<String>, String> {
    let mut out = BufReader::new(child.stdout.take().expect("stdout piped"));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = Vec::new();
        while out.read_until(b'\n', &mut line).is_ok_and(|read| read > 0) {
            // Once the lines are taken nobody receives: the rest is dropped.
            let _ = tx.send(String::from_utf8_lossy(&line).trim().to_string());
            line.clear();
        }
    });
    let deadline = Instant::now() + DEADLINE;
    let mut lines = Vec::new();
    while lines.len() < n {
        let e = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) => {
                lines.push(line);
                continue;
            }
            Err(e) => e,
        };
        // Stdout ends a moment before the process does: give it a second to be reaped.
        let reaped = Instant::now() + Duration::from_secs(1);
        let mut status = child.try_wait().ok().flatten();
        while status.is_none()
            && e == mpsc::RecvTimeoutError::Disconnected
            && Instant::now() < reaped
        {
            std::thread::sleep(Duration::from_millis(10));
            status = child.try_wait().ok().flatten();
        }
        let how = match status {
            Some(status) => format!("it ended: {status}"),
            None => "it was still running, and is killed".to_string(),
        };
        let _ = child.kill();
        let _ = child.wait();
        let mut err = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut err);
        }
        return Err(format!(
            "waiting for {n} lines on stdout: {e}; read {lines:?}; {how}; stderr: {err:?}"
        ));
    }
    Ok(lines)
}

/// Reads `child`'s stderr, if it is piped, on a thread until it ends, printing each line to
/// the test's output after `name`, so a child that logs a lot never blocks on a full pipe and
/// what it said shows with a failed test. Each line is also sent to the receiver returned,
/// for a test waiting for one; dropping the receiver is fine.
#[allow(dead_code)] // Only the connectors' tests pipe a child's stderr and keep it running.
pub fn drain_stderr(child: &mut Child, name: &str) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    let Some(stderr) = child.stderr.take() else {
        return rx;
    };
    let name = name.to_string();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { return };
            eprintln!("{name}: {line}");
            let _ = tx.send(line);
        }
    });
    rx
}
