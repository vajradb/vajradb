//! A buffer's lock goes with the process that holds it: a killed connector leaves nothing
//! held. In its own test binary, so no other test's open buffer is inherited by the child
//! between its fork and exec.
#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use vajradb_connect::Buffer;

/// Run by `a_killed_holder_leaves_the_lock_free` in a child process: opens the buffer in
/// `VAJRADB_TEST_DIR`, says so, and waits to be killed.
#[test]
#[ignore]
fn holder_child() {
    let Ok(dir) = std::env::var("VAJRADB_TEST_DIR") else {
        return;
    };
    let _b = Buffer::open(Path::new(&dir), 1 << 20).unwrap();
    println!("open");
    std::thread::sleep(std::time::Duration::from_secs(60));
}

#[test]
fn a_killed_holder_leaves_the_lock_free() {
    let dir = std::env::temp_dir().join(format!("vajradb-connect-kill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "holder_child", "--ignored", "--nocapture"])
        .env("VAJRADB_TEST_DIR", &dir)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let out = BufReader::new(child.stdout.take().unwrap());
    // libtest prints the test's name on the same line first.
    assert!(out.lines().any(|l| l.unwrap().ends_with("open")));
    let e = Buffer::open(&dir, 1 << 20)
        .err()
        .expect("held by the child");
    assert!(e.to_string().contains(&*dir.to_string_lossy()), "{e}");
    child.kill().unwrap(); // SIGKILL: no chance to clean up
    child.wait().unwrap();
    Buffer::open(&dir, 1 << 20).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}
