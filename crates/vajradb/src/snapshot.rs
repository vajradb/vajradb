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
//! the archive must accept a block it already has. Memory holds only the codec's kept points,
//! so for a tag that is not lossless, sealing reads the log once more for the block's raw
//! readings ([`Block::raw`]); the archive stores them instead when that is smaller.
//!
//! A point not after its tag's current value is late: it is logged like any other, kept
//! exactly and apart, and sealed into a block of its own, which readers merge in
//! ([`crate::query::Series::of`]).
//!
//! Every point carries a [`Quality`]. A tag's codec runs separately on each stretch of equal
//! quality, so no segment crosses a change and the bound holds within every stretch. Of a Bad
//! stretch, a tag that is not lossless stores only the first point and a point at each change
//! of code, with value 0: a Bad reading's value is not a measurement.
//!
//! Log record: `len: u32`, `xxh64(payload): u64`, then `payload`: for each point, `tag_len:
//! u16`, the tag in UTF-8, `t: i64`, `v: f64`, `quality: u32`, all little-endian.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use twox_hash::XxHash64;

use crate::catalog::{Codec, Settings};
use crate::codec::{Deadband, Pla, Point, SwingingDoor};
use crate::file::Result;

/// A reading's quality: an OPC UA status code. The top two bits are the severity: Good (0),
/// Uncertain (`0x4000_0000`) or Bad (`0x8000_0000`; the reserved `0xC000_0000` counts as Bad).
pub type Quality = u32;

/// The quality of a reading that came without one.
pub const GOOD: Quality = 0;

/// Whether `q` has Bad severity.
pub fn is_bad(q: Quality) -> bool {
    q >= 0x8000_0000
}

/// A sealed block: one tag's stored points, on the grid `step` (0 for lossless), and the
/// quality of each. `hold` says how the points are read: each value held until the next
/// ([`crate::codec::hold`], step tags) or linear interpolation between them. A `late` block
/// holds the tag's late points since the last seal, exactly (`step` 0), one per timestamp
/// (the last written), in time order.
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub tag: String,
    pub step: f64,
    pub hold: bool,
    pub late: bool,
    pub points: Vec<Point>,
    pub quality: Vec<Quality>,
    /// For a block of a tag that is not lossless, its lossless form: every on-time reading
    /// since the last seal, exactly as written, with its quality; a Bad reading's value is
    /// 0, as in the bounded form, since it is not a measurement. The archive
    /// stores whichever form is smaller; both are within the tag's `dev` of every reading.
    /// `None` for lossless tags and late blocks.
    pub raw: Option<Readings>,
}

/// Readings in time order, and the quality of each.
pub type Readings = (Vec<Point>, Vec<Quality>);

#[derive(Clone, Debug)]
enum State {
    Door(SwingingDoor),
    Pla(Pla),
    Band(Deadband),
    Lossless,
    /// A Bad stretch of a tag that is not lossless: stores its first point, with value 0.
    Bad {
        started: bool,
    },
}

impl State {
    fn new(s: Settings, q: Quality) -> Self {
        if is_bad(q) && s.codec != Codec::Lossless {
            return State::Bad { started: false };
        }
        match s.codec {
            Codec::SwingingDoor => State::Door(SwingingDoor::new(s.dev, s.step).max_gap(s.max_gap)),
            Codec::Pla => State::Pla(Pla::new(s.dev, s.step).max_gap(s.max_gap)),
            Codec::Deadband => State::Band(Deadband::new(s.dev, s.step).max_gap(s.max_gap)),
            Codec::Lossless => State::Lossless,
        }
    }

    fn push(&mut self, p: Point, out: &mut Vec<Point>) {
        match self {
            State::Door(c) => c.push(p, out),
            State::Pla(c) => c.push(p, out),
            State::Band(c) => c.push(p, out),
            State::Lossless => out.push(p),
            State::Bad { started } => {
                if !*started {
                    out.push((p.0, 0.0));
                    *started = true;
                }
            }
        }
    }

    fn finish(self, out: &mut Vec<Point>) {
        match self {
            State::Door(c) => c.finish(out),
            State::Pla(c) => c.finish(out),
            State::Band(c) => c.finish(out),
            State::Lossless | State::Bad { .. } => {}
        }
    }
}

struct Tag {
    settings: Settings,
    /// The codec for the current stretch, and the stretch's quality.
    state: State,
    quality: Quality,
    /// Points made final since the last seal, and the quality of each.
    kept: Vec<Point>,
    kept_quality: Vec<Quality>,
    /// The last point written, sealed or not.
    current: (Point, Quality),
    /// The time of the current value when the block began (`None` for a tag first seen in
    /// it): with it, the log tells on-time readings from late ones as [`Snapshot::write`] did.
    base: Option<i64>,
    /// Late points since the last seal, as written.
    late: Vec<(Point, Quality)>,
}

/// Looks up a tag's settings in the catalog.
type Lookup = Box<dyn Fn(&str) -> Option<Settings> + Send>;

/// Each tag's current value and unsealed points, backed by a write-ahead log in a directory.
pub struct Snapshot {
    wal: File,
    dir: PathBuf,
    /// Each tag's settings, from the catalog; `None` for a tag it does not have.
    settings: Lookup,
    tags: HashMap<String, Tag>,
    /// Readings applied since the last seal (replayed from the log too), late ones included.
    readings: usize,
}

/// What a query reads from the snapshot ([`crate::query::Series::of`]): a [`Snapshot`], or a
/// [`View`] copied out of it.
pub trait Unsealed {
    /// As [`Snapshot::unsealed`].
    fn unsealed(&self, tag: &str) -> (Vec<Point>, Vec<Quality>);
    /// As [`Snapshot::late`].
    fn late(&self, tag: &str) -> Vec<(Point, Quality)>;
}

impl Unsealed for Snapshot {
    fn unsealed(&self, tag: &str) -> (Vec<Point>, Vec<Quality>) {
        Snapshot::unsealed(self, tag)
    }
    fn late(&self, tag: &str) -> Vec<(Point, Quality)> {
        Snapshot::late(self, tag)
    }
}

/// Some tags' unsealed and late points, copied out of a snapshot ([`Snapshot::view`]); a tag
/// not copied has none.
#[derive(Clone, Debug, Default)]
pub struct View(HashMap<String, Tail>);

/// A tag's points in a [`View`].
#[derive(Clone, Debug, Default)]
struct Tail {
    unsealed: (Vec<Point>, Vec<Quality>),
    late: Vec<(Point, Quality)>,
}

impl Unsealed for View {
    fn unsealed(&self, tag: &str) -> (Vec<Point>, Vec<Quality>) {
        self.0
            .get(tag)
            .map(|v| v.unsealed.clone())
            .unwrap_or_default()
    }
    fn late(&self, tag: &str) -> Vec<(Point, Quality)> {
        self.0.get(tag).map(|v| v.late.clone()).unwrap_or_default()
    }
}

impl Snapshot {
    /// Opens the snapshot in `dir`, creating it if needed, and replays its log. A tag's
    /// settings come from `settings` (the catalog) when the tag is first seen and again at
    /// each seal, so a change takes effect at the tag's next block.
    ///
    /// `sealed` gives each tag in the archive its last sealed point. The log is emptied at
    /// each seal, so without them a restart would forget each tag's current value, take a
    /// point older than sealed ones as on time, and replay a late point logged since as on
    /// time too. They are applied before the log is replayed. Errors if a tag in `sealed` or
    /// in the log is not in the catalog.
    pub fn open(
        dir: &Path,
        settings: impl Fn(&str) -> Option<Settings> + Send + 'static,
        sealed: impl IntoIterator<Item = (String, (Point, Quality))>,
    ) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join("wal");
        let wal = OpenOptions::new().create(true).append(true).open(&path)?;
        let log = fs::read(&path)?;
        let mut snapshot = Snapshot {
            wal,
            dir: dir.to_path_buf(),
            settings: Box::new(settings),
            tags: HashMap::new(),
            readings: 0,
        };
        for (tag, last) in sealed {
            snapshot.resume(&tag, last)?;
        }
        let mut at = 0;
        while let Some((points, next)) = record(&log, at) {
            for (tag, p, q) in points {
                snapshot.apply(&tag, p, q)?;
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

    /// Writes a batch of points, each with its quality, and returns once it is on disk. A
    /// point not after its tag's current value is late (see the module docs). Nothing is
    /// written if any point's tag is not in the catalog, or a value is not finite, unless
    /// its tag is lossless or the point is Bad.
    pub fn write(&mut self, points: &[(&str, Point, Quality)]) -> Result<()> {
        let mut payload = Vec::new();
        for &(tag, (t, v), q) in points {
            let codec = self.settings_of(tag)?.codec;
            if !v.is_finite() && !is_bad(q) && codec != Codec::Lossless {
                return Err(format!("{tag}: value {v} at {t} is not finite").into());
            }
            let len = u16::try_from(tag.len()).map_err(|_| format!("tag too long: {tag}"))?;
            payload.extend(len.to_le_bytes());
            payload.extend(tag.as_bytes());
            payload.extend(t.to_le_bytes());
            payload.extend(v.to_le_bytes());
            payload.extend(q.to_le_bytes());
        }
        let len = u32::try_from(payload.len()).map_err(|_| "batch too large")?;
        let mut rec = Vec::with_capacity(12 + payload.len());
        rec.extend(len.to_le_bytes());
        rec.extend(XxHash64::oneshot(0, &payload).to_le_bytes());
        rec.extend(&payload);
        self.wal.write_all(&rec)?;
        self.wal.sync_data()?;
        for &(tag, p, q) in points {
            self.apply(tag, p, q)?;
        }
        Ok(())
    }

    /// Gives `tag` its last sealed point, `last`, as current value, before the log is
    /// replayed ([`Snapshot::open`]).
    fn resume(&mut self, tag: &str, last: (Point, Quality)) -> Result<()> {
        let settings = self.settings_of(tag)?;
        self.tags.insert(
            tag.to_string(),
            Tag {
                settings,
                state: State::new(settings, last.1),
                quality: last.1,
                kept: Vec::new(),
                kept_quality: Vec::new(),
                current: last,
                base: Some(last.0.0),
                late: Vec::new(),
            },
        );
        Ok(())
    }

    /// How many tags have a current value.
    pub fn tag_count(&self) -> usize {
        self.tags.len()
    }

    /// How many readings were written since the last seal (those replayed from the log on
    /// open included), late ones too: what the next seal hands to the archive, before the
    /// codecs thin them.
    pub fn unsealed_readings(&self) -> usize {
        self.readings
    }

    /// The last point written for `tag`, sealed or not, and its quality.
    pub fn current(&self, tag: &str) -> Option<(Point, Quality)> {
        self.tags.get(tag).map(|g| g.current)
    }

    /// `tag`'s points since the last seal, and the quality of each: those made final, then
    /// the current value if it comes later. The last segment is open, so between the last
    /// final point and the current value the bound does not hold yet.
    pub fn unsealed(&self, tag: &str) -> (Vec<Point>, Vec<Quality>) {
        let Some(g) = self.tags.get(tag) else {
            return (Vec::new(), Vec::new());
        };
        let (mut points, mut quality) = (g.kept.clone(), g.kept_quality.clone());
        if points.last().is_none_or(|p| p.0 < g.current.0.0) {
            points.push(g.current.0);
            quality.push(g.current.1);
        }
        (points, quality)
    }

    /// `tag`'s late points since the last seal, in the order written.
    pub fn late(&self, tag: &str) -> Vec<(Point, Quality)> {
        self.tags.get(tag).map_or_else(Vec::new, |g| g.late.clone())
    }

    /// A copy of what a query reads from the snapshot for each of `tags` (their unsealed and
    /// late points), to read on without the snapshot.
    pub fn view<'a>(&self, tags: impl IntoIterator<Item = &'a str>) -> View {
        View(
            (tags.into_iter())
                .map(|t| {
                    let unsealed = self.unsealed(t);
                    (
                        t.to_string(),
                        Tail {
                            unsealed,
                            late: self.late(t),
                        },
                    )
                })
                .collect(),
        )
    }

    /// Ends every tag's block and passes the blocks to `archive`. Only if it returns `Ok` is
    /// the log emptied and each tag's codec started afresh; otherwise nothing changes.
    pub fn seal(&mut self, archive: impl FnOnce(Vec<Block>) -> Result<()>) -> Result<()> {
        let mut raw = self.raw()?;
        let mut blocks = Vec::new();
        for (tag, g) in &self.tags {
            let mut points = g.kept.clone();
            g.state.clone().finish(&mut points);
            let mut quality = g.kept_quality.clone();
            quality.resize(points.len(), g.quality);
            if !points.is_empty() {
                let step = match g.settings.codec {
                    Codec::Lossless => 0.0,
                    _ => g.settings.step,
                };
                blocks.push(Block {
                    tag: tag.clone(),
                    step,
                    hold: g.settings.codec == Codec::Deadband,
                    late: false,
                    points,
                    quality,
                    raw: raw.remove(tag),
                });
            }
            if !g.late.is_empty() {
                // One point per timestamp, the last written: newest first, then a stable sort.
                let mut late: Vec<_> = g.late.iter().rev().copied().collect();
                late.sort_by_key(|(p, _)| p.0);
                late.dedup_by_key(|(p, _)| p.0);
                blocks.push(Block {
                    tag: tag.clone(),
                    step: 0.0,
                    hold: g.settings.codec == Codec::Deadband,
                    late: true,
                    points: late.iter().map(|x| x.0).collect(),
                    quality: late.iter().map(|x| x.1).collect(),
                    raw: None,
                });
            }
        }
        blocks.sort_by(|a, b| (&a.tag, a.late).cmp(&(&b.tag, b.late)));
        archive(blocks)?;
        self.wal.set_len(0)?;
        self.wal.sync_all()?;
        self.readings = 0;
        for (tag, g) in self.tags.iter_mut() {
            g.settings = (self.settings)(tag).unwrap_or(g.settings);
            g.state = State::new(g.settings, g.quality);
            g.kept.clear();
            g.kept_quality.clear();
            g.late.clear();
            g.base = Some(g.current.0.0);
        }
        Ok(())
    }

    /// Forgets `tag`: its current value and its codec's state, as if it had never been
    /// written. Errors, forgetting nothing, unless the log is empty (right after a seal):
    /// otherwise a restart would replay its points.
    pub fn forget(&mut self, tag: &str) -> Result<()> {
        if self.wal.metadata()?.len() > 0 {
            return Err("the write-ahead log is not empty: seal first".into());
        }
        self.tags.remove(tag);
        Ok(())
    }

    /// The on-time readings in the log of each tag that is not lossless, and their qualities.
    /// A reading is on time when it is after the tag's current value, as in [`Snapshot::apply`].
    // ponytail: reads the whole log at each seal, one seal's worth; keep raw points in memory
    // instead if the extra read shows up next to the seal's encoding.
    fn raw(&self) -> Result<HashMap<String, Readings>> {
        let log = fs::read(self.dir.join("wal"))?;
        let mut raw: HashMap<String, (Option<i64>, Readings)> = HashMap::new();
        let mut at = 0;
        while let Some((points, next)) = record(&log, at) {
            for (tag, p, q) in points {
                let Some(g) = self.tags.get(&tag) else {
                    continue;
                };
                if g.settings.codec == Codec::Lossless {
                    continue;
                }
                let (last, (points, quality)) =
                    raw.entry(tag).or_insert((g.base, Readings::default()));
                if last.is_none_or(|t| p.0 > t) {
                    *last = Some(p.0);
                    points.push((p.0, if is_bad(q) { 0.0 } else { p.1 }));
                    quality.push(q);
                }
            }
            at = next;
        }
        Ok(raw
            .into_iter()
            .filter(|(_, (_, r))| !r.0.is_empty())
            .map(|(tag, (_, r))| (tag, r))
            .collect())
    }

    fn settings_of(&self, tag: &str) -> Result<Settings> {
        match self.tags.get(tag) {
            Some(g) => Ok(g.settings),
            None => (self.settings)(tag).ok_or_else(|| format!("{tag}: not in the catalog").into()),
        }
    }

    fn apply(&mut self, tag: &str, p: Point, q: Quality) -> Result<()> {
        let settings = self.settings_of(tag)?;
        let late = self.tags.get(tag).is_some_and(|g| p.0 <= g.current.0.0);
        self.readings += 1;
        let g = self.tags.entry(tag.to_string()).or_insert_with(|| Tag {
            settings,
            state: State::new(settings, q),
            quality: q,
            kept: Vec::new(),
            kept_quality: Vec::new(),
            current: (p, q),
            base: None,
            late: Vec::new(),
        });
        if late {
            // Late. Of a Bad reading only the status is kept, as in a Bad stretch.
            let v = if is_bad(q) && settings.codec != Codec::Lossless {
                0.0
            } else {
                p.1
            };
            g.late.push(((p.0, v), q));
            if p.0 == g.current.0.0 {
                g.current = ((p.0, v), q);
            }
            return Ok(());
        }
        if q != g.quality {
            // A quality change ends the stretch: finish its codec and start afresh.
            std::mem::replace(&mut g.state, State::new(settings, q)).finish(&mut g.kept);
            g.kept_quality.resize(g.kept.len(), g.quality);
            g.quality = q;
        }
        g.state.push(p, &mut g.kept);
        g.kept_quality.resize(g.kept.len(), q);
        g.current = (p, q);
        Ok(())
    }
}

/// A point as the log holds it: tag, point, quality.
type Logged = (String, Point, Quality);

/// The points of the log record at `at`, and where the next one starts; `None` at the end of
/// the log or at a record that is short or fails its checksum.
fn record(log: &[u8], at: usize) -> Option<(Vec<Logged>, usize)> {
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
        let q = u32::from_le_bytes(payload.get(i + 18 + n..i + 22 + n)?.try_into().ok()?);
        points.push((tag.to_string(), (t, v), q));
        i += 22 + n;
    }
    Some((points, at + 12 + len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::swinging_door;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    /// Tag `exact` is lossless, `pla` and `band` use those codecs, and every other tag is
    /// swinging door; all with dev 0.5, step 0.1.
    fn settings(tag: &str) -> Option<Settings> {
        let codec = match tag {
            "exact" => Codec::Lossless,
            "pla" => Codec::Pla,
            "band" => Codec::Deadband,
            _ => Codec::SwingingDoor,
        };
        Some(match tag {
            "exact" => Settings {
                codec,
                dev: 0.0,
                step: 0.0,
                max_gap: 0,
            },
            _ => Settings {
                codec,
                dev: 0.5,
                step: 0.1,
                max_gap: 0,
            },
        })
    }

    /// Batch `i`: one point for each tag at time `i`, on a noisy sine.
    fn batch(i: i64) -> [(&'static str, Point, Quality); 2] {
        let v = 50.0 + 10.0 * (i as f64 / 30.0).sin() + ((i * 7919) % 13) as f64 / 13.0;
        [("exact", (i, v), GOOD), ("door", (i, v), GOOD)]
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
        let mut s = Snapshot::open(Path::new(&dir), settings, []).unwrap();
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

        let mut s = Snapshot::open(&dir, settings, []).unwrap();
        // Every acknowledged batch is back, in order, and nothing else: a later batch may also
        // have reached the disk before the kill, but only whole.
        let exact = s.unsealed("exact").0;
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
        // The lossless form comes from the log, so it survives the kill too.
        assert_eq!(blocks[0].raw, Some((raw.clone(), vec![GOOD; raw.len()])));
        assert_eq!(blocks[1].raw, None); // a lossless tag's block is its lossless form
        // Writing goes on after recovery and sealing.
        s.write(&batch(n)).unwrap();
        drop(s);
        let s = Snapshot::open(&dir, settings, []).unwrap();
        assert_eq!(s.unsealed("exact").0, vec![batch(n)[0].1]);
        assert_eq!(s.current("door"), Some((batch(n)[1].1, GOOD)));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn counts_tags_and_unsealed_readings_through_seals_and_replay() {
        let dir = temp_dir("counts");
        let mut s = Snapshot::open(&dir, settings, []).unwrap();
        assert_eq!((s.tag_count(), s.unsealed_readings()), (0, 0));
        for i in 0..10 {
            s.write(&batch(i)).unwrap();
        }
        s.write(&[("door", (3, 1.0), GOOD)]).unwrap(); // late
        assert_eq!((s.tag_count(), s.unsealed_readings()), (2, 21));
        drop(s);
        // Replayed from the log.
        let mut s = Snapshot::open(&dir, settings, []).unwrap();
        assert_eq!((s.tag_count(), s.unsealed_readings()), (2, 21));
        s.seal(|_| Ok(())).unwrap();
        assert_eq!((s.tag_count(), s.unsealed_readings()), (2, 0));
        // A refused batch counts nothing.
        assert!(s.write(&[("door", (20, f64::NAN), GOOD)]).is_err());
        assert_eq!(s.unsealed_readings(), 0);
        s.forget("door").unwrap();
        assert_eq!(s.tag_count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quality_changes_split_segments_and_bad_keeps_only_status() {
        const UNCERTAIN: Quality = 0x4000_0000;
        const BAD: Quality = 0x8000_0000;
        const BAD_COMM: Quality = 0x808A_0000;
        let quality = |i: i64| match i {
            300..500 => UNCERTAIN,
            700..760 => BAD,
            760..800 => BAD_COMM,
            _ => GOOD,
        };
        let value = |i: i64| match quality(i) {
            q if is_bad(q) => f64::NAN,
            _ => batch(i)[0].1.1,
        };
        let dir = temp_dir("quality");
        let mut s = Snapshot::open(&dir, settings, []).unwrap();
        for chunk in (0..1000).collect::<Vec<i64>>().chunks(10) {
            let points: Vec<_> = chunk
                .iter()
                .flat_map(|&i| {
                    ["door", "pla", "band", "exact"].map(|t| (t, (i, value(i)), quality(i)))
                })
                .collect();
            s.write(&points).unwrap();
        }
        // Quality survives a restart: replay rebuilds the same stretches.
        let before: Vec<_> = ["door", "pla", "band"].map(|t| s.unsealed(t)).into();
        drop(s);
        let mut s = Snapshot::open(&dir, settings, []).unwrap();
        let after: Vec<_> = ["door", "pla", "band"].map(|t| s.unsealed(t)).into();
        assert_eq!(before, after);
        let mut blocks = Vec::new();
        s.seal(|b| {
            blocks = b;
            Ok(())
        })
        .unwrap();
        for b in &blocks {
            // Every stored point is an input timestamp and carries that input's quality.
            for (p, &q) in b.points.iter().zip(&b.quality) {
                assert_eq!(q, quality(p.0), "{}: quality at {}", b.tag, p.0);
            }
            if b.tag == "exact" {
                assert_eq!(b.points.len(), 1000); // lossless keeps every point, Bad ones too
                assert_eq!(b.raw, None);
                continue;
            }
            // The lossless form is every reading as written, with its quality, and a Bad
            // reading's value (NaN here) is 0.
            let (raw, raw_q) = b.raw.clone().unwrap();
            let bits = |p: &[Point]| p.iter().map(|p| (p.0, p.1.to_bits())).collect::<Vec<_>>();
            let written: Vec<Point> = (0..1000)
                .map(|i| (i, if is_bad(quality(i)) { 0.0 } else { value(i) }))
                .collect();
            assert_eq!(bits(&raw), bits(&written), "{}", b.tag);
            assert_eq!(
                raw_q,
                (0..1000).map(quality).collect::<Vec<_>>(),
                "{}",
                b.tag
            );
            // A Bad stretch is stored as its status changes only, with value 0.
            let bad: Vec<Point> = b
                .points
                .iter()
                .copied()
                .filter(|p| is_bad(quality(p.0)))
                .collect();
            assert_eq!(bad, vec![(700, 0.0), (760, 0.0)], "{}", b.tag);
            // Every Good or Uncertain input lies between stored points of its own quality (no
            // segment crosses a change) and within the bound.
            let read = if b.tag == "band" {
                crate::codec::hold
            } else {
                crate::codec::interpolate
            };
            for i in (0..1000).filter(|&i| !is_bad(quality(i))) {
                let at = b.points.partition_point(|p| p.0 < i);
                let next = b.points[at];
                if next.0 != i {
                    let prev = b.points[at - 1];
                    assert_eq!(
                        quality(prev.0),
                        quality(i),
                        "{}: segment crosses into {i}",
                        b.tag
                    );
                    if b.tag != "band" {
                        assert_eq!(
                            quality(next.0),
                            quality(i),
                            "{}: segment crosses at {i}",
                            b.tag
                        );
                    }
                }
                let err = (read(&b.points, i) - value(i)).abs();
                assert!(err <= 0.5 + 1e-9, "{}: error {err} at {i}", b.tag);
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compresses_each_tag_with_its_catalog_settings() {
        use crate::catalog::Catalog;
        use crate::codec::{Deadband, pla};
        use std::sync::{Arc, RwLock};
        let dir = temp_dir("catalog");
        let line = Settings {
            codec: Codec::Pla,
            dev: 0.5,
            step: 0.1,
            max_gap: 0,
        };
        let step = Settings {
            codec: Codec::Deadband,
            dev: 1.0,
            step: 0.1,
            max_gap: 20,
        };
        let mut c = Catalog::open(&dir).unwrap();
        c.set("line", line).unwrap();
        c.set("step", step).unwrap();
        drop(c);

        // After a restart, the catalog drives the snapshot.
        let open = || {
            let c = Arc::new(RwLock::new(Catalog::open(&dir).unwrap()));
            let lookup = c.clone();
            let s = Snapshot::open(&dir, move |t| lookup.read().unwrap().get(t), []).unwrap();
            (c, s)
        };
        let (catalog, mut s) = open();
        let raw: Vec<Point> = (0..500).map(|i| batch(i)[0].1).collect();
        for &p in &raw[..250] {
            s.write(&[("line", p, GOOD), ("step", p, GOOD)]).unwrap();
        }
        let unknown = s
            .write(&[("nope", (1, 1.0), GOOD)])
            .unwrap_err()
            .to_string();
        assert_eq!(unknown, "nope: not in the catalog");
        // A change of settings waits for the tag's next block.
        catalog
            .write()
            .unwrap()
            .set("line", Settings { dev: 2.0, ..line })
            .unwrap();
        let mut blocks = Vec::new();
        s.seal(|b| {
            blocks.extend(b);
            Ok(())
        })
        .unwrap();
        for &p in &raw[250..] {
            s.write(&[("line", p, GOOD), ("step", p, GOOD)]).unwrap();
        }
        // The unsealed half survives a restart (the catalog's file opens once at a time).
        drop((s, catalog));
        let (_, mut s) = open();
        s.seal(|b| {
            blocks.extend(b);
            Ok(())
        })
        .unwrap();
        let get = |tag: &str, n: usize| blocks.iter().filter(|b| b.tag == tag).nth(n).unwrap();
        assert_eq!(get("line", 0).points, pla(&raw[..250], 0.5, 0.1));
        assert_eq!(get("line", 1).points, pla(&raw[250..], 2.0, 0.1));
        // The step tag's maximum gap reaches its codec.
        let (mut band, mut kept) = (Deadband::new(1.0, 0.1).max_gap(20), Vec::new());
        for &p in &raw[..250] {
            band.push(p, &mut kept);
        }
        band.finish(&mut kept);
        assert_eq!(get("step", 0).points, kept);
        assert!(kept.windows(2).all(|w| w[1].0 - w[0].0 <= 20));
        assert!(get("step", 0).hold && !get("line", 0).hold);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resumes_from_the_last_sealed_point() {
        let dir = temp_dir("resume");
        let sealed = || {
            [
                ("a".to_string(), ((10, 1.0), GOOD)),
                ("b".to_string(), ((5, 1.0), GOOD)),
            ]
        };
        let mut s = Snapshot::open(&dir, settings, sealed()).unwrap();
        assert_eq!(s.current("a"), Some(((10, 1.0), GOOD)));
        s.write(&[("a", (10, 2.0), GOOD)]).unwrap(); // late: not after the sealed point
        assert_eq!(s.late("a"), [((10, 2.0), GOOD)]);
        s.write(&[("a", (11, 2.0), GOOD)]).unwrap();
        // After a crash the log replays after the sealed points: the late point stays late.
        drop(s);
        let mut s = Snapshot::open(&dir, settings, sealed()).unwrap();
        assert_eq!(s.late("a"), [((10, 2.0), GOOD)]);
        assert_eq!(s.unsealed("a").0, [(11, 2.0)]);
        assert_eq!(s.current("a"), Some(((11, 2.0), GOOD)));
        assert_eq!(s.current("b"), Some(((5, 1.0), GOOD)));
        // Nothing new to seal for a tag that was only resumed.
        s.seal(|blocks| {
            let tags: Vec<_> = blocks.iter().map(|b| (&b.tag[..], b.late)).collect();
            assert_eq!(tags, [("a", false), ("a", true)]);
            // The point at the resumed time was late, so it is not an on-time reading.
            assert_eq!(blocks[0].raw, Some((vec![(11, 2.0)], vec![GOOD])));
            Ok(())
        })
        .unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keeps_late_points_apart_and_seals_the_last_per_time() {
        let dir = temp_dir("late");
        let mut s = Snapshot::open(&dir, settings, []).unwrap();
        for t in 10..20 {
            s.write(&[("door", (t, 1.0), GOOD)]).unwrap();
        }
        let before = s.unsealed("door");
        s.write(&[("door", (12, 7.0), GOOD), ("door", (3, 5.0), GOOD)])
            .unwrap();
        s.write(&[
            ("door", (12, 8.0), GOOD),
            ("door", (15, f64::NAN), 0x8000_0000),
        ])
        .unwrap();
        s.write(&[("door", (19, 9.0), GOOD)]).unwrap(); // at the current time
        assert_eq!(
            s.unsealed("door").0[..before.0.len() - 1],
            before.0[..before.0.len() - 1]
        );
        assert_eq!(s.current("door"), Some(((19, 9.0), GOOD)));
        drop(s);
        let mut s = Snapshot::open(&dir, settings, []).unwrap(); // replayed from the log
        assert_eq!(s.late("door").len(), 5);
        s.seal(|blocks| {
            let late = blocks.iter().find(|b| b.late).unwrap();
            assert_eq!(late.raw, None);
            // The lossless form holds the on-time readings only: late ones are apart.
            let on_time = blocks.iter().find(|b| !b.late).unwrap();
            let readings: Vec<Point> = (10..20).map(|t| (t, 1.0)).collect();
            assert_eq!(on_time.raw, Some((readings, vec![GOOD; 10])));
            assert_eq!(late.step, 0.0);
            // Time order, the last written at 12, and a Bad value stored as 0.
            assert_eq!(late.points, [(3, 5.0), (12, 8.0), (15, 0.0), (19, 9.0)]);
            assert_eq!(late.quality, [GOOD, GOOD, 0x8000_0000, GOOD]);
            Ok(())
        })
        .unwrap();
        assert_eq!(s.late("door"), []);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn drops_a_torn_record_and_keeps_writing() {
        let dir = temp_dir("torn");
        let mut s = Snapshot::open(&dir, settings, []).unwrap();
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
        let mut s = Snapshot::open(&dir, settings, []).unwrap();
        assert_eq!(s.current("exact"), Some((batch(1)[0].1, GOOD)));
        s.write(&batch(2)).unwrap();
        drop(s);
        let s = Snapshot::open(&dir, settings, []).unwrap();
        assert_eq!(
            s.unsealed("exact").0,
            (0..3).map(|i| batch(i)[0].1).collect::<Vec<_>>()
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_a_bad_batch_whole() {
        let dir = temp_dir("reject");
        let mut s = Snapshot::open(&dir, settings, []).unwrap();
        s.write(&[("door", (5, 1.0), GOOD)]).unwrap();
        let nan = s.write(&[("exact", (1, 1.0), GOOD), ("door", (6, f64::NAN), GOOD)]);
        assert!(nan.unwrap_err().to_string().starts_with("door: value NaN"));
        s.write(&[("exact", (6, f64::NAN), GOOD)]).unwrap(); // lossless keeps anything
        assert_eq!(s.current("exact").map(|c| c.0.0), Some(6));
        assert_eq!(s.unsealed("exact").0.len(), 1);
        // The rejected batches left no trace, in memory or in the log.
        drop(s);
        let s = Snapshot::open(&dir, settings, []).unwrap();
        assert_eq!(s.unsealed("door").0, vec![(5, 1.0)]);
        assert_eq!(s.unsealed("exact").0.len(), 1);
        assert_eq!(s.late("exact"), []);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_archive_keeps_everything() {
        let dir = temp_dir("seal");
        let mut s = Snapshot::open(&dir, settings, []).unwrap();
        for i in 0..10 {
            s.write(&batch(i)).unwrap();
        }
        assert!(s.seal(|_| Err("archive down".into())).is_err());
        drop(s);
        let s = Snapshot::open(&dir, settings, []).unwrap();
        assert_eq!(s.unsealed("exact").0.len(), 10);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn forgets_a_tag_only_once_sealed() {
        let dir = temp_dir("forget");
        let mut s = Snapshot::open(&dir, settings, []).unwrap();
        for i in 0..10 {
            s.write(&batch(i)).unwrap();
        }
        assert!(s.forget("door").is_err()); // its points are still in the log
        assert_eq!(s.current("door").unwrap().0, (9, batch(9)[1].1.1));
        s.seal(|_| Ok(())).unwrap();
        s.forget("door").unwrap();
        assert_eq!(s.current("door"), None);
        assert_eq!(s.unsealed("door").0, []);
        // Written again, it starts afresh: an older time is on time, not late.
        s.write(&[("door", (3, 1.0), GOOD)]).unwrap();
        assert_eq!(s.late("door"), []);
        drop(s);
        let s = Snapshot::open(&dir, settings, []).unwrap();
        assert_eq!(s.current("door"), Some(((3, 1.0), GOOD)));
        assert!(s.current("exact").is_none()); // sealed, and not resumed here
        fs::remove_dir_all(&dir).unwrap();
    }
}
