//! The catalog subsystem: the tags and each tag's storage settings, kept durably.
//!
//! The catalog lives in one text file, `catalog.tsv`, one tag per line: the tag, its codec,
//! `dev`, `step` and `max_gap`, separated by tabs (a line without `max_gap`, as written before
//! it existed, means 0), then, only for a tag with [`Metadata`], its description, its unit,
//! its `stale_after` if set (a whole number: the only column after the unit without `=`) and
//! a column per label, `key=value`. A tag without metadata has the five columns 0.1 wrote, so a
//! catalog without metadata is the same file it was. No field may hold a control character
//! (tabs and line breaks are the separators), so nothing is escaped. The file is readable and
//! editable by hand, and rewritten whole and atomically (a synced temporary file, then a
//! rename) on every change.
//!
//! The directory's time unit, the one every timestamp in it is in, is in a file of its own,
//! `time_unit`, holding its name (`s`, `ms`, `us` or `ns`) and a newline. It is written once,
//! atomically, when the directory is created, and never changes. A directory created before
//! it existed has a catalog file but no `time_unit`: its unit is milliseconds, and the file is
//! written when it is opened.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::file::Result;

/// How a tag is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    /// Continuous tag: swinging door ([`crate::codec::SwingingDoor`]).
    SwingingDoor,
    /// Continuous tag: segments that need not connect ([`crate::codec::Pla`]).
    Pla,
    /// Step tag ([`crate::codec::Deadband`]).
    Deadband,
    /// Every point exactly as written.
    Lossless,
}

impl Codec {
    const NAMES: [(Codec, &str); 4] = [
        (Codec::SwingingDoor, "swinging_door"),
        (Codec::Pla, "pla"),
        (Codec::Deadband, "deadband"),
        (Codec::Lossless, "lossless"),
    ];

    /// The codec's name in the catalog file.
    pub fn name(self) -> &'static str {
        Self::NAMES.iter().find(|(c, _)| *c == self).unwrap().1
    }

    /// The codec with this name, if any.
    pub fn from_name(name: &str) -> Option<Codec> {
        Self::NAMES
            .iter()
            .find(|(_, n)| *n == name)
            .map(|(c, _)| *c)
    }
}

/// The unit of a data directory's timestamps: whole units since the Unix epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Seconds,
    Milliseconds,
    Microseconds,
    Nanoseconds,
}

impl Unit {
    const NAMES: [(Unit, &str); 4] = [
        (Unit::Seconds, "s"),
        (Unit::Milliseconds, "ms"),
        (Unit::Microseconds, "us"),
        (Unit::Nanoseconds, "ns"),
    ];

    /// The unit's name: `s`, `ms`, `us` or `ns`, as the `time_unit` file and the options hold it.
    pub fn name(self) -> &'static str {
        Self::NAMES.iter().find(|(u, _)| *u == self).unwrap().1
    }

    /// The unit with this name, if any.
    pub fn from_name(name: &str) -> Option<Unit> {
        Self::NAMES
            .iter()
            .find(|(_, n)| *n == name)
            .map(|(u, _)| *u)
    }

    /// `t` in this unit as a time in `to`, exactly: `None` if it is not a whole number of
    /// `to` (1500 microseconds in milliseconds) or does not fit in an `i64`. Never panics.
    pub fn convert(self, t: i64, to: Unit) -> Option<i64> {
        let digits = |u: Unit| 3 * Self::NAMES.iter().position(|(x, _)| *x == u).unwrap() as u32;
        let (from, to) = (digits(self), digits(to));
        if to >= from {
            t.checked_mul(10i64.pow(to - from))
        } else {
            let f = 10i64.pow(from - to);
            (t % f == 0).then_some(t / f)
        }
    }
}

/// A tag's storage settings. `dev`, `step` and `max_gap` are ignored for [`Codec::Lossless`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub codec: Codec,
    pub dev: f64,
    pub step: f64,
    /// The maximum time between stored points, in the tag's time unit; 0 means none.
    pub max_gap: i64,
}

impl Settings {
    /// An error unless the codecs accept these settings: `dev` finite and at least 0, `step`
    /// from 0 to `2 * dev`, and `max_gap` at least 0.
    pub fn check(&self) -> Result<()> {
        if self.codec == Codec::Lossless {
            return Ok(());
        }
        let (dev, step) = (self.dev, self.step);
        if !dev.is_finite() || dev < 0.0 {
            return Err(format!("dev must be finite and at least 0, not {dev}").into());
        }
        if !(0.0..=2.0 * dev).contains(&step) {
            return Err(
                format!("step must be from 0 to 2 * dev ({}), not {step}", 2.0 * dev).into(),
            );
        }
        if self.max_gap < 0 {
            return Err(format!("max_gap must be at least 0, not {}", self.max_gap).into());
        }
        Ok(())
    }
}

/// About a tag, for people, agents and monitoring: what it measures and how often it should
/// update. It never changes how the tag is stored. Empty fields (and a `stale_after` of 0)
/// are unset.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Metadata {
    pub description: String,
    /// The engineering unit of the values, such as `degC` or `m3/h`.
    pub unit: String,
    /// `key=value` labels, such as `area=1`.
    pub labels: BTreeMap<String, String>,
    /// The longest the tag should go without a new current value, in the directory's time
    /// unit: older than this, it is stale (see [`Metadata::is_stale`]). 0 means none.
    pub stale_after: i64,
}

impl Metadata {
    /// Whether every field is unset.
    pub fn is_empty(&self) -> bool {
        self.description.is_empty()
            && self.unit.is_empty()
            && self.labels.is_empty()
            && self.stale_after == 0
    }

    /// Whether a tag whose current value is at `last` (`None`: it has none) is stale at `now`
    /// when it should update within `age`: it has no value, or its value is older than
    /// `now - age`. Never panics.
    pub fn is_stale(last: Option<i64>, now: i64, age: i64) -> bool {
        last.is_none_or(|t| t < now.saturating_sub(age))
    }

    /// An error unless the catalog file can hold this: no control characters anywhere, label
    /// keys not empty and without `=`, and `stale_after` at least 0.
    pub fn check(&self) -> Result<()> {
        if self.stale_after < 0 {
            return Err(format!("stale_after must be at least 0, not {}", self.stale_after).into());
        }
        let control = |s: &str| s.chars().any(char::is_control);
        if control(&self.description) || control(&self.unit) {
            return Err("a description or unit may not hold control characters".into());
        }
        for (k, v) in &self.labels {
            if k.is_empty() || k.contains('=') || control(k) || control(v) {
                return Err(format!(
                    "not a valid label {k:?}={v:?}: the key must be non-empty and without '=', \
                     and neither may hold control characters"
                )
                .into());
            }
        }
        Ok(())
    }
}

/// An error unless `tag` can be a tag name: not empty, at most 65,535 bytes (the write-ahead
/// log's limit), and without control characters (the catalog file's separators).
pub fn check_tag(tag: &str) -> Result<()> {
    if tag.is_empty() || tag.len() > u16::MAX as usize || tag.chars().any(char::is_control) {
        return Err(format!("not a valid tag name: {tag:?}").into());
    }
    Ok(())
}

/// The tags and their settings, stored in a directory.
pub struct Catalog {
    path: PathBuf,
    tags: BTreeMap<String, (Settings, Metadata)>,
    unit: Unit,
}

impl Catalog {
    /// Opens the catalog in `dir`, creating the directory if needed; no file means no tags.
    /// Same as [`Catalog::open_in`] without a unit: the directory's own, milliseconds if new.
    pub fn open(dir: &Path) -> Result<Self> {
        Self::open_in(dir, None)
    }

    /// Opens the catalog in `dir`, creating the directory if needed, and with it the
    /// directory's time unit (see the module's documentation). A new directory, one without a
    /// catalog file, is created in `unit`, milliseconds if `None`; the unit is on disk when
    /// this returns. An error naming both units if `unit` is given and the directory is in
    /// another: times are never converted.
    pub fn open_in(dir: &Path, unit: Option<Unit>) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join("catalog.tsv");
        let mut tags = BTreeMap::new();
        let text = match fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let unit_path = dir.join("time_unit");
        let stored = match fs::read_to_string(&unit_path) {
            Ok(name) => Some(Unit::from_name(name.trim()).ok_or_else(|| {
                format!("{}: no time unit {:?}", unit_path.display(), name.trim())
            })?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        // A catalog file without a unit was written before units were recorded: milliseconds.
        let existing = stored.or(text.is_some().then_some(Unit::Milliseconds));
        let unit = match (existing, unit) {
            (Some(have), Some(asked)) if have != asked => {
                return Err(format!(
                    "{}: the data directory's times are in {}, not {} as asked",
                    dir.display(),
                    have.name(),
                    asked.name()
                )
                .into());
            }
            (Some(have), _) => have,
            (None, asked) => asked.unwrap_or(Unit::Milliseconds),
        };
        if stored.is_none() {
            write_atomic(&unit_path, &format!("{}\n", unit.name()))?;
        }
        let text = text.unwrap_or_default();
        for (i, line) in text.lines().enumerate() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let bad = || {
                format!(
                    "{}:{}: expected tag, codec, dev, step[, max_gap[, description, unit[, \
                     stale_after], key=value...]]",
                    path.display(),
                    i + 1
                )
            };
            let fields: Vec<_> = line.split('\t').collect();
            let (tag, codec, dev, step, max_gap, rest) = match fields[..] {
                [tag, codec, dev, step] => (tag, codec, dev, step, "0", &[][..]),
                [tag, codec, dev, step, max_gap, ref rest @ ..] => {
                    (tag, codec, dev, step, max_gap, rest)
                }
                _ => return Err(bad().into()),
            };
            let mut metadata = Metadata::default();
            if let [description, rest @ ..] = rest {
                metadata.description = description.to_string();
                if let [unit, labels @ ..] = rest {
                    metadata.unit = unit.to_string();
                    let mut labels = labels;
                    // A label always has `=`; `stale_after` never does.
                    if let [after, rest @ ..] = labels
                        && !after.contains('=')
                    {
                        metadata.stale_after = after.parse().map_err(|_| bad())?;
                        labels = rest;
                    }
                    for label in labels {
                        let (k, v) = label.split_once('=').ok_or_else(bad)?;
                        metadata.labels.insert(k.to_string(), v.to_string());
                    }
                }
            }
            let settings = Settings {
                codec: Codec::from_name(codec).ok_or_else(bad)?,
                dev: dev.parse().map_err(|_| bad())?,
                step: step.parse().map_err(|_| bad())?,
                max_gap: max_gap.parse().map_err(|_| bad())?,
            };
            check_tag(tag)?;
            settings.check()?;
            metadata.check()?;
            tags.insert(tag.to_string(), (settings, metadata));
        }
        Ok(Catalog { path, tags, unit })
    }

    /// The unit every timestamp in the directory is in.
    pub fn unit(&self) -> Unit {
        self.unit
    }

    /// `tag`'s settings, if it is in the catalog.
    pub fn get(&self, tag: &str) -> Option<Settings> {
        self.tags.get(tag).map(|e| e.0)
    }

    /// `tag`'s metadata, if it is in the catalog (empty if it has none).
    pub fn metadata(&self, tag: &str) -> Option<&Metadata> {
        self.tags.get(tag).map(|e| &e.1)
    }

    /// Every tag and its settings, by name.
    pub fn tags(&self) -> impl Iterator<Item = (&str, Settings)> {
        self.tags.iter().map(|(t, e)| (t.as_str(), e.0))
    }

    /// Adds `tag` or changes its settings, keeping its metadata, and returns once the catalog
    /// is on disk. A tag already being written keeps its old settings until its next seal.
    pub fn set(&mut self, tag: &str, settings: Settings) -> Result<()> {
        self.define(tag, Some(settings), None)
    }

    /// Adds `tag` or changes it, and returns once the catalog is on disk: its settings if
    /// `settings` is given (else they stay), its metadata if `metadata` is given (else it
    /// stays; a new tag has none). An error, and nothing changed, for a tag not in the catalog
    /// without `settings`, or settings or metadata the catalog refuses.
    pub fn define(
        &mut self,
        tag: &str,
        settings: Option<Settings>,
        metadata: Option<Metadata>,
    ) -> Result<()> {
        check_tag(tag)?;
        let old = self.tags.get(tag).cloned();
        let settings = match (settings, &old) {
            (Some(s), _) => s,
            (None, Some(old)) => old.0,
            (None, None) => return Err(format!("no tag {tag:?}").into()),
        };
        settings.check()?;
        let metadata = metadata.unwrap_or_else(|| old.clone().map(|e| e.1).unwrap_or_default());
        metadata.check()?;
        let old = self.tags.insert(tag.to_string(), (settings, metadata));
        if let Err(e) = self.save() {
            match old {
                Some(old) => self.tags.insert(tag.to_string(), old),
                None => self.tags.remove(tag),
            };
            return Err(e);
        }
        Ok(())
    }

    /// Removes `tag` and returns once the catalog is on disk: `true` if it was there, `false`
    /// (and nothing written) if not. Its history is the archive's to hide
    /// ([`crate::archive::Archive::delete`]).
    pub fn remove(&mut self, tag: &str) -> Result<bool> {
        let Some(old) = self.tags.remove(tag) else {
            return Ok(false);
        };
        if let Err(e) = self.save() {
            self.tags.insert(tag.to_string(), old);
            return Err(e);
        }
        Ok(true)
    }

    // ponytail: rewrites the whole file per change; fine to tens of thousands of tags, an
    // append-only log if tags are added at a high rate.
    fn save(&self) -> Result<()> {
        let mut text = String::from("# tag\tcodec\tdev\tstep\tmax_gap\n");
        for (tag, (s, m)) in &self.tags {
            // f64's Display prints the shortest text that reads back as the same number.
            let (codec, dev, step, gap) = (s.codec.name(), s.dev, s.step, s.max_gap);
            text += &format!("{tag}\t{codec}\t{dev}\t{step}\t{gap}");
            if !m.is_empty() {
                text += &format!("\t{}\t{}", m.description, m.unit);
                if m.stale_after != 0 {
                    text += &format!("\t{}", m.stale_after);
                }
                for (k, v) in &m.labels {
                    text += &format!("\t{k}={v}");
                }
            }
            text.push('\n');
        }
        write_atomic(&self.path, &text)
    }
}

/// Replaces `path` with `text` atomically: a synced temporary file, then a rename, synced.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    fs::rename(&tmp, path)?;
    #[cfg(unix)]
    File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vajradb-catalog-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn units_convert_exactly_or_not_at_all() {
        use Unit::*;
        assert_eq!(Seconds.convert(-2, Nanoseconds), Some(-2_000_000_000));
        assert_eq!(Microseconds.convert(1_500_000, Seconds), None);
        assert_eq!(Microseconds.convert(-3000, Milliseconds), Some(-3));
        assert_eq!(Microseconds.convert(1500, Milliseconds), None);
        assert_eq!(Milliseconds.convert(i64::MAX, Milliseconds), Some(i64::MAX));
        assert_eq!(Seconds.convert(i64::MAX / 1000 + 1, Milliseconds), None);
        assert_eq!(Nanoseconds.convert(i64::MIN, Seconds), None);
        assert_eq!(
            Nanoseconds.convert(-9_223_372_036_000_000_000, Seconds),
            Some(-9_223_372_036)
        );
    }

    #[test]
    fn tags_and_settings_survive_a_restart() {
        let dir = temp_dir("restart");
        let mut c = Catalog::open(&dir).unwrap();
        let door = Settings {
            codec: Codec::SwingingDoor,
            dev: 0.1 + 0.2,
            step: 0.01,
            max_gap: 60_000,
        };
        let exact = Settings {
            codec: Codec::Lossless,
            dev: 0.0,
            step: 0.0,
            max_gap: 0,
        };
        c.set("plant/area1/TI-101", door).unwrap();
        c.set("plant/area1/FQ-200", exact).unwrap();
        c.set("plant/area1/TI-101", Settings { dev: 0.5, ..door })
            .unwrap(); // a change
        drop(c);
        let mut c = Catalog::open(&dir).unwrap();
        assert_eq!(
            c.get("plant/area1/TI-101"),
            Some(Settings { dev: 0.5, ..door })
        );
        assert_eq!(c.get("plant/area1/FQ-200"), Some(exact));
        assert_eq!(c.get("plant/area1/XX-999"), None);
        assert_eq!(c.tags().count(), 2);
        assert!(c.remove("plant/area1/FQ-200").unwrap());
        assert!(!c.remove("plant/area1/FQ-200").unwrap());
        assert_eq!(Catalog::open(&dir).unwrap().get("plant/area1/FQ-200"), None);
        c.set("plant/area1/FQ-200", exact).unwrap();
        // Values come back exactly, such as 0.1 + 0.2 = 0.30000000000000004.
        c.set("odd", door).unwrap();
        assert_eq!(
            Catalog::open(&dir).unwrap().get("odd").unwrap().dev,
            0.1 + 0.2
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_bad_settings_and_tags() {
        let dir = temp_dir("reject");
        let mut c = Catalog::open(&dir).unwrap();
        let s = Settings {
            codec: Codec::Pla,
            dev: 0.5,
            step: 0.1,
            max_gap: 0,
        };
        for bad in [
            Settings { dev: -1.0, ..s },
            Settings { dev: f64::NAN, ..s },
            Settings { step: 1.5, ..s }, // more than 2 * dev
            Settings { max_gap: -1, ..s },
        ] {
            assert!(c.set("t", bad).is_err(), "{bad:?}");
        }
        for tag in ["", "a\tb", "a\nb"] {
            assert!(c.set(tag, s).is_err(), "{tag:?}");
        }
        assert_eq!(c.tags().count(), 0);
        // A hand-edited file with a mistake is reported with its line.
        fs::write(
            dir.join("catalog.tsv"),
            "# tag\tcodec\tdev\tstep\nt\tzip\t1\t0\n",
        )
        .unwrap();
        let err = Catalog::open(&dir).err().unwrap().to_string();
        assert!(
            err.contains("catalog.tsv:2: expected tag, codec, dev, step[, max_gap"),
            "{err}"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_directory_records_its_unit_and_reopens_with_it() {
        let dir = temp_dir("unit");
        let c = Catalog::open_in(&dir, Some(Unit::Seconds)).unwrap();
        assert_eq!(c.unit(), Unit::Seconds);
        drop(c);
        assert_eq!(fs::read_to_string(dir.join("time_unit")).unwrap(), "s\n");
        // Reopened without a unit, or with the same one: still seconds, without a tag set.
        assert_eq!(Catalog::open(&dir).unwrap().unit(), Unit::Seconds);
        let c = Catalog::open_in(&dir, Some(Unit::Seconds)).unwrap();
        assert_eq!(c.unit(), Unit::Seconds);
        // Another unit is refused, naming both.
        let e = Catalog::open_in(&dir, Some(Unit::Nanoseconds))
            .err()
            .unwrap();
        let e = e.to_string();
        assert!(e.contains("in s, not ns"), "{e}");
        // Without asking, a new directory is in milliseconds.
        let ms = temp_dir("unit-ms");
        assert_eq!(Catalog::open(&ms).unwrap().unit(), Unit::Milliseconds);
        assert_eq!(fs::read_to_string(ms.join("time_unit")).unwrap(), "ms\n");
        for d in [dir, ms] {
            fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn a_directory_from_before_units_opens_as_milliseconds() {
        let dir = temp_dir("old");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("catalog.tsv"), "t\tlossless\t0\t0\t0\n").unwrap();
        let e = Catalog::open_in(&dir, Some(Unit::Seconds)).err().unwrap();
        assert!(e.to_string().contains("in ms, not s"), "{e}");
        let c = Catalog::open(&dir).unwrap();
        assert_eq!((c.unit(), c.tags().count()), (Unit::Milliseconds, 1));
        assert_eq!(fs::read_to_string(dir.join("time_unit")).unwrap(), "ms\n");
        // A unit file that says nothing known is an error, not a guess.
        fs::write(dir.join("time_unit"), "minutes\n").unwrap();
        assert!(Catalog::open(&dir).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn metadata_survives_a_restart_and_leaves_settings_alone() {
        let dir = temp_dir("metadata");
        let mut c = Catalog::open(&dir).unwrap();
        let s = Settings {
            codec: Codec::Pla,
            dev: 0.5,
            step: 0.1,
            max_gap: 0,
        };
        c.set("plant/area1/pump3/flow", s).unwrap();
        c.set("bare", s).unwrap();
        let m = Metadata {
            description: "Pump 3 discharge flow, °C=no".into(),
            unit: "m3/h".into(),
            labels: [("area", "1"), ("kind", "pump"), ("empty", "")]
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .into(),
            ..Default::default()
        };
        // Metadata alone: the settings stay.
        c.define("plant/area1/pump3/flow", None, Some(m.clone()))
            .unwrap();
        // New settings alone: the metadata stays.
        c.set("plant/area1/pump3/flow", Settings { dev: 1.0, ..s })
            .unwrap();
        // Only labels: the description and unit columns are there, empty.
        let labels = Metadata {
            labels: m.labels.clone(),
            ..Default::default()
        };
        c.define("labels_only", Some(s), Some(labels.clone()))
            .unwrap();
        let c = Catalog::open(&dir).unwrap();
        assert_eq!(c.metadata("plant/area1/pump3/flow"), Some(&m));
        assert_eq!(c.get("plant/area1/pump3/flow").unwrap().dev, 1.0);
        assert_eq!(c.metadata("labels_only"), Some(&labels));
        assert_eq!(c.metadata("bare"), Some(&Metadata::default()));
        assert_eq!(c.metadata("nope"), None);
        // A tag without metadata keeps the five columns 0.1 wrote.
        let text = fs::read_to_string(dir.join("catalog.tsv")).unwrap();
        assert!(text.contains("\nbare\tpla\t0.5\t0.1\t0\n"), "{text}");
        drop(c);
        // Refused: metadata without a tag, and what the file cannot hold.
        let mut c = Catalog::open(&dir).unwrap();
        assert!(c.define("nope", None, Some(m.clone())).is_err());
        for bad in [
            Metadata {
                description: "two\nlines".into(),
                ..Default::default()
            },
            Metadata {
                unit: "a\tb".into(),
                ..Default::default()
            },
            Metadata {
                labels: [("a=b".to_string(), "c".to_string())].into(),
                ..Default::default()
            },
            Metadata {
                labels: [(String::new(), "c".to_string())].into(),
                ..Default::default()
            },
        ] {
            assert!(
                c.define("bare", None, Some(bad.clone())).is_err(),
                "{bad:?}"
            );
        }
        assert_eq!(c.metadata("bare"), Some(&Metadata::default()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stale_after_is_metadata_kept_apart_from_labels() {
        let dir = temp_dir("stale");
        let mut c = Catalog::open(&dir).unwrap();
        let s = Settings {
            codec: Codec::Lossless,
            dev: 0.0,
            step: 0.0,
            max_gap: 0,
        };
        let alone = Metadata {
            stale_after: 60_000,
            ..Default::default()
        };
        let labelled = Metadata {
            stale_after: 5,
            labels: [("12".to_string(), "x".to_string())].into(),
            ..Default::default()
        };
        c.define("alone", Some(s), Some(alone.clone())).unwrap();
        c.define("labelled", Some(s), Some(labelled.clone()))
            .unwrap();
        let bad = Metadata {
            stale_after: -1,
            ..Default::default()
        };
        assert!(c.define("alone", None, Some(bad)).is_err());
        let text = fs::read_to_string(dir.join("catalog.tsv")).unwrap();
        assert!(
            text.contains("\nalone\tlossless\t0\t0\t0\t\t\t60000\n"),
            "{text}"
        );
        assert!(
            text.contains("\nlabelled\tlossless\t0\t0\t0\t\t\t5\t12=x\n"),
            "{text}"
        );
        let c = Catalog::open(&dir).unwrap();
        assert_eq!(c.metadata("alone"), Some(&alone));
        assert_eq!(c.metadata("labelled"), Some(&labelled));
        // Not a number where stale_after would be: refused with its line.
        fs::write(dir.join("catalog.tsv"), "t\tlossless\t0\t0\t0\t\t\tsoon\n").unwrap();
        let e = Catalog::open(&dir).err().unwrap().to_string();
        assert!(e.contains("catalog.tsv:1:"), "{e}");
        // Stale: no value, or a value older than now - age.
        assert!(Metadata::is_stale(None, 100, 10));
        assert!(Metadata::is_stale(Some(89), 100, 10));
        assert!(!Metadata::is_stale(Some(90), 100, 10));
        assert!(!Metadata::is_stale(Some(i64::MIN), i64::MIN, i64::MAX));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reads_files_without_max_gap() {
        let dir = temp_dir("four");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("catalog.tsv"),
            "# tag\tcodec\tdev\tstep\nt\tdeadband\t0.5\t0.1\nu\tpla\t1\t0.1\t3600\n",
        )
        .unwrap();
        let c = Catalog::open(&dir).unwrap();
        assert_eq!(c.get("t").unwrap().max_gap, 0);
        assert_eq!(c.get("u").unwrap().max_gap, 3600);
        fs::remove_dir_all(&dir).unwrap();
    }
}
