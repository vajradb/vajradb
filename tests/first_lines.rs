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
/// Panics if `child`'s stdout is not piped, or if the lines do not come in time or stdout
/// ends first: then `child` is killed and the panic carries the lines read so far and, if it
/// is piped, `child`'s stderr.
pub fn first_lines(child: &mut Child, n: usize) -> Vec<String> {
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
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) => lines.push(line),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let mut err = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = stderr.read_to_string(&mut err);
                }
                panic!("waiting for {n} lines on stdout: {e}; read {lines:?}; stderr: {err:?}");
            }
        }
    }
    lines
}
