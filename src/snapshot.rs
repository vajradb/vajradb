//! The snapshot subsystem: each tag's current value and its points not yet sealed, backed by
//! a write-ahead log.
//!
//! [`Snapshot::write`] appends a batch of points to the log as one record and syncs it to disk
//! before returning, so a point is acknowledged only once it is durable. Each point then runs
//! through its tag's streaming codec. [`Snapshot::open`] replays the log through the same
//! codecs, which are deterministic, so the state after a crash is the state before it. A
//! record torn by a crash fails its checksum and is cut off; its batch was never acknowledged.
//!
//! [`Snapshot::seal`] ends every tag's block and hands the blocks to the archive, and empties
//! the log only once the archive has stored them. A crash between the two replays the log, so
//! the archive must accept a block it already has.
//!
//! Log record: `len: u32`, `xxh64(payload): u64`, then `payload`: for each point, `tag_len:
//! u16`, the tag in UTF-8, `t: i64`, `v: f64`, all little-endian.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

use twox_hash::XxHash64;

use crate::codec::{Deadband, Pla, Point, SwingingDoor};
use crate::file::Result;

/// How a tag is stored.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Codec {
    /// Continuous tag: swinging door ([`SwingingDoor`]).
    SwingingDoor,
    /// Continuous tag: segments that need not connect ([`Pla`]).
    Pla,
    /// Step tag ([`Deadband`]).
    Deadband,
    /// Every point exactly as written.
    Lossless,
}

/// A tag's storage settings. `dev` and `step` are ignored for [`Codec::Lossless`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub codec: Codec,
    pub dev: f64,
    pub step: f64,
}

/// A sealed block: one tag's stored points, on the grid `step` (0 for lossless).
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub tag: String,
    pub step: f64,
    pub points: Vec<Point>,
}

#[derive(Clone, Debug)]
enum State {
    Door(SwingingDoor),
    Pla(Pla),
    Band(Deadband),
    Lossless,
}

impl State {
    fn new(s: Settings) -> Self {
        match s.codec {
            Codec::SwingingDoor => State::Door(SwingingDoor::new(s.dev, s.step)),
            Codec::Pla => State::Pla(Pla::new(s.dev, s.step)),
            Codec::Deadband => State::Band(Deadband::new(s.dev, s.step)),
            Codec::Lossless => State::Lossless,
        }
    }

    fn push(&mut self, p: Point, out: &mut Vec<Point>) {
        match self {
            State::Door(c) => c.push(p, out),
            State::Pla(c) => c.push(p, out),
            State::Band(c) => c.push(p, out),
            State::Lossless => out.push(p),
        }
    }

    fn finish(self, out: &mut Vec<Point>) {
        match self {
            State::Door(c) => c.finish(out),
            State::Pla(c) => c.finish(out),
            State::Band(c) => c.finish(out),
            State::Lossless => {}
        }
    }
}

struct Tag {
    settings: Settings,
    state: State,
    /// Points the codec has made final since the last seal.
    kept: Vec<Point>,
    /// The last point written, sealed or not.
    current: Point,
}

/// Each tag's current value and unsealed points, backed by a write-ahead log in a directory.
pub struct Snapshot {
    wal: File,
    // ponytail: a fixed lookup until the catalog subsystem exists; it will hand settings in.
    settings: fn(&str) -> Settings,
    tags: HashMap<String, Tag>,
}

impl Snapshot {
    /// Opens the snapshot in `dir`, creating it if needed, and replays its log. A tag's
    /// settings come from `settings` the first time the tag is seen.
    pub fn open(dir: &Path, settings: fn(&str) -> Settings) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join("wal");
        let wal = OpenOptions::new().create(true).append(true).open(&path)?;
        let log = fs::read(&path)?;
        let mut snapshot = Snapshot {
            wal,
            settings,
            tags: HashMap::new(),
        };
        let mut at = 0;
        while let Some((points, next)) = record(&log, at) {
            for (tag, p) in points {
                snapshot.apply(&tag, p);
            }
            at = next;
        }
        if at < log.len() {
            // A torn last record: never acknowledged, so drop it.
            snapshot.wal.set_len(at as u64)?;
            snapshot.wal.sync_all()?;
        }
        Ok(snapshot)
    }

    /// Writes a batch of points and returns once it is on disk. Nothing is written if any
    /// point is not after its tag's current value (late data is not handled yet) or, for a
    /// tag that is not lossless, is not finite.
    pub fn write(&mut self, points: &[(&str, Point)]) -> Result<()> {
        let mut last: HashMap<&str, i64> = HashMap::new();
        let mut payload = Vec::new();
        for &(tag, (t, v)) in points {
            let prev = last
                .get(tag)
                .copied()
                .or_else(|| self.tags.get(tag).map(|g| g.current.0));
            if prev.is_some_and(|prev| t <= prev) {
                return Err(format!("{tag}: timestamp {t} is not after {}", prev.unwrap()).into());
            }
            if !v.is_finite() && self.settings_of(tag).codec != Codec::Lossless {
                return Err(format!("{tag}: value {v} at {t} is not finite").into());
            }
            let len = u16::try_from(tag.len()).map_err(|_| format!("tag too long: {tag}"))?;
            payload.extend(len.to_le_bytes());
            payload.extend(tag.as_bytes());
            payload.extend(t.to_le_bytes());
            payload.extend(v.to_le_bytes());
            last.insert(tag, t);
        }
        let len = u32::try_from(payload.len()).map_err(|_| "batch too large")?;
        let mut rec = Vec::with_capacity(12 + payload.len());
        rec.extend(len.to_le_bytes());
        rec.extend(XxHash64::oneshot(0, &payload).to_le_bytes());
        rec.extend(&payload);
        self.wal.write_all(&rec)?;
        self.wal.sync_data()?;
        for &(tag, p) in points {
            self.apply(tag, p);
        }
        Ok(())
    }

    /// The last point written for `tag`, sealed or not.
    pub fn current(&self, tag: &str) -> Option<Point> {
        self.tags.get(tag).map(|g| g.current)
    }

    /// `tag`'s points since the last seal: those its codec has made final, then the current
    /// value if it comes later. The last segment is open, so between the last final point
    /// and the current value the bound does not hold yet.
    pub fn unsealed(&self, tag: &str) -> Vec<Point> {
        let Some(g) = self.tags.get(tag) else {
            return Vec::new();
        };
        let mut points = g.kept.clone();
        if points.last().is_none_or(|p| p.0 < g.current.0) {
            points.push(g.current);
        }
        points
    }

    /// Ends every tag's block and passes the blocks to `archive`. Only if it returns `Ok` is
    /// the log emptied and each tag's codec started afresh; otherwise nothing changes.
    pub fn seal(&mut self, archive: impl FnOnce(Vec<Block>) -> Result<()>) -> Result<()> {
        let mut blocks = Vec::new();
        for (tag, g) in &self.tags {
            let mut points = g.kept.clone();
            g.state.clone().finish(&mut points);
            if !points.is_empty() {
                let step = match g.settings.codec {
                    Codec::Lossless => 0.0,
                    _ => g.settings.step,
                };
                blocks.push(Block {
                    tag: tag.clone(),
                    step,
                    points,
                });
            }
        }
        blocks.sort_by(|a, b| a.tag.cmp(&b.tag));
        archive(blocks)?;
        self.wal.set_len(0)?;
        self.wal.sync_all()?;
        for g in self.tags.values_mut() {
            g.state = State::new(g.settings);
            g.kept.clear();
        }
        Ok(())
    }

    fn settings_of(&self, tag: &str) -> Settings {
        self.tags
            .get(tag)
            .map_or_else(|| (self.settings)(tag), |g| g.settings)
    }

    fn apply(&mut self, tag: &str, p: Point) {
        let settings = self.settings_of(tag);
        let g = self.tags.entry(tag.to_string()).or_insert_with(|| Tag {
            settings,
            state: State::new(settings),
            kept: Vec::new(),
            current: p,
        });
        g.state.push(p, &mut g.kept);
        g.current = p;
    }
}

/// The points of the log record at `at`, and where the next one starts; `None` at the end of
/// the log or at a record that is short or fails its checksum.
fn record(log: &[u8], at: usize) -> Option<(Vec<(String, Point)>, usize)> {
    let len = u32::from_le_bytes(log.get(at..at + 4)?.try_into().ok()?) as usize;
    let sum = u64::from_le_bytes(log.get(at + 4..at + 12)?.try_into().ok()?);
    let payload = log.get(at + 12..at + 12 + len)?;
    if XxHash64::oneshot(0, payload) != sum {
        return None;
    }
    let mut points = Vec::new();
    let mut i = 0;
    while i < payload.len() {
        let n = u16::from_le_bytes(payload.get(i..i + 2)?.try_into().ok()?) as usize;
        let tag = std::str::from_utf8(payload.get(i + 2..i + 2 + n)?).ok()?;
        let t = i64::from_le_bytes(payload.get(i + 2 + n..i + 10 + n)?.try_into().ok()?);
        let v = f64::from_le_bytes(payload.get(i + 10 + n..i + 18 + n)?.try_into().ok()?);
        points.push((tag.to_string(), (t, v)));
        i += 18 + n;
    }
    Some((points, at + 12 + len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::swinging_door;
    use std::io::{BufRead, BufReader};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    /// Tag `exact` is lossless; every other tag is swinging door with dev 0.5, step 0.1.
    fn settings(tag: &str) -> Settings {
        match tag {
            "exact" => Settings {
                codec: Codec::Lossless,
                dev: 0.0,
                step: 0.0,
            },
            _ => Settings {
                codec: Codec::SwingingDoor,
                dev: 0.5,
                step: 0.1,
            },
        }
    }

    /// Batch `i`: one point for each tag at time `i`, on a noisy sine.
    fn batch(i: i64) -> [(&'static str, Point); 2] {
        let v = 50.0 + 10.0 * (i as f64 / 30.0).sin() + ((i * 7919) % 13) as f64 / 13.0;
        [("exact", (i, v)), ("door", (i, v))]
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vajradb-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// Run by `recovers_every_acknowledged_point_after_a_kill` in a child process: writes
    /// batches forever, printing each one's number once it is acknowledged.
    #[test]
    #[ignore]
    fn writer_child() {
        let Ok(dir) = std::env::var("VAJRADB_TEST_DIR") else {
            return;
        };
        let mut s = Snapshot::open(Path::new(&dir), settings).unwrap();
        let mut out = std::io::stdout();
        for i in 0..=i64::MAX {
            s.write(&batch(i)).unwrap();
            writeln!(out, "acked {i}").unwrap();
            out.flush().unwrap();
        }
    }

    #[test]
    fn recovers_every_acknowledged_point_after_a_kill() {
        let dir = temp_dir("kill");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "snapshot::tests::writer_child", "--ignored"])
            .args(["--nocapture", "--test-threads=1"])
            .env("VAJRADB_TEST_DIR", &dir)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut acked = -1;
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            if let Some((_, i)) = line.unwrap().rsplit_once("acked ") {
                acked = i.parse().unwrap();
                if acked >= 300 {
                    child.kill().unwrap(); // SIGKILL, mid-write or not
                    break;
                }
            }
        }
        child.wait().unwrap();
        assert!(
            acked >= 300,
            "the writer stopped after {acked} acknowledged batches"
        );

        let mut s = Snapshot::open(&dir, settings).unwrap();
        // Every acknowledged batch is back, in order, and nothing else: a later batch may also
        // have reached the disk before the kill, but only whole.
        let exact = s.unsealed("exact");
        let n = exact.len() as i64;
        assert!(n > acked, "recovered {n} batches, {acked} acknowledged");
        let raw: Vec<Point> = (0..n).map(|i| batch(i)[0].1).collect();
        assert_eq!(exact, raw);
        // The swinging door tag's state was rebuilt exactly: sealing gives what the codec
        // gives on the same points.
        let mut blocks = Vec::new();
        s.seal(|b| {
            blocks = b;
            Ok(())
        })
        .unwrap();
        assert_eq!(blocks[0].points, swinging_door(&raw, 0.5, 0.1));
        assert_eq!(blocks[1].points, raw);
        // Writing goes on after recovery and sealing.
        s.write(&batch(n)).unwrap();
        drop(s);
        let s = Snapshot::open(&dir, settings).unwrap();
        assert_eq!(s.unsealed("exact"), vec![batch(n)[0].1]);
        assert_eq!(s.current("door"), Some(batch(n)[1].1));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn drops_a_torn_record_and_keeps_writing() {
        let dir = temp_dir("torn");
        let mut s = Snapshot::open(&dir, settings).unwrap();
        for i in 0..3 {
            s.write(&batch(i)).unwrap();
        }
        drop(s);
        // Cut the last record short, as a crash mid-write would.
        let wal = dir.join("wal");
        let len = fs::metadata(&wal).unwrap().len();
        OpenOptions::new()
            .write(true)
            .open(&wal)
            .unwrap()
            .set_len(len - 5)
            .unwrap();
        let mut s = Snapshot::open(&dir, settings).unwrap();
        assert_eq!(s.current("exact"), Some(batch(1)[0].1));
        s.write(&batch(2)).unwrap();
        drop(s);
        let s = Snapshot::open(&dir, settings).unwrap();
        assert_eq!(
            s.unsealed("exact"),
            (0..3).map(|i| batch(i)[0].1).collect::<Vec<_>>()
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_a_bad_batch_whole() {
        let dir = temp_dir("reject");
        let mut s = Snapshot::open(&dir, settings).unwrap();
        s.write(&[("door", (5, 1.0))]).unwrap();
        let late = s.write(&[("exact", (1, 1.0)), ("door", (5, 2.0))]);
        assert!(
            late.unwrap_err()
                .to_string()
                .starts_with("door: timestamp 5")
        );
        let nan = s.write(&[("door", (6, f64::NAN))]);
        assert!(nan.is_err());
        s.write(&[("exact", (6, f64::NAN))]).unwrap(); // lossless keeps anything
        assert_eq!(s.current("exact").map(|p| p.0), Some(6));
        // The rejected batches left no trace, in memory or in the log.
        drop(s);
        let s = Snapshot::open(&dir, settings).unwrap();
        assert_eq!(s.unsealed("door"), vec![(5, 1.0)]);
        assert_eq!(s.unsealed("exact").len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_archive_keeps_everything() {
        let dir = temp_dir("seal");
        let mut s = Snapshot::open(&dir, settings).unwrap();
        for i in 0..10 {
            s.write(&batch(i)).unwrap();
        }
        assert!(s.seal(|_| Err("archive down".into())).is_err());
        drop(s);
        let s = Snapshot::open(&dir, settings).unwrap();
        assert_eq!(s.unsealed("exact").len(), 10);
        fs::remove_dir_all(&dir).unwrap();
    }
}
