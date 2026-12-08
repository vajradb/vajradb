//! VajraDB: an open-source time-series historian for industrial data.

pub mod archive;
pub mod catalog;
pub mod codec;
pub mod file;
pub mod query;
pub mod snapshot;

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;

/// Locks the data directory `dir` for this process, creating it if needed: an advisory lock
/// on the file `lock` in it, held until the returned file is dropped and released by the
/// operating system when the process ends, killed or not. Every process that opens a data
/// directory (the server, the command-line tool offline) takes it first, since even opening
/// one writes to it. An error naming the directory if another process holds it.
pub fn lock(dir: &Path) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!(
                "{}: another process holds this data directory (a running server?)",
                dir.display()
            ),
        )),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_locked_directory_is_refused() {
        let dir = std::env::temp_dir().join(format!("vajradb-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let held = super::lock(&dir).unwrap();
        let e = super::lock(&dir).unwrap_err().to_string();
        assert!(
            e.contains(&*dir.to_string_lossy()) && e.contains("another"),
            "{e}"
        );
        // Release is checked across processes in vajradb-cli's tests: here a child spawned by
        // another test could hold the lock between its fork and exec.
        drop(held);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
