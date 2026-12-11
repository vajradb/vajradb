//! The catalog subsystem: the tags, each tag's id, storage settings and metadata, and the
//! directory's time unit, kept durably.
//!
//! The catalog is one [redb](https://www.redb.org) database file in the data directory,
//! `catalog.redb`, with three tables: `names`, each tag's name to its id; `tags`, each id to
//! the tag as one line of text: the tag, its codec, `dev`, `step` and `max_gap`, separated by
//! tabs, then, only for a tag with [`Metadata`], its description, its unit, its `stale_after`
//! if set (a whole number: the only column after the unit without `=`) and a column per label,
//! `key=value`; and `meta`, the directory's time unit (`time_unit`: `s`, `ms`, `us` or `ns`),
//! set when the directory is created and never changed, and the next tag id (`next_id`). No
//! field may hold a control character (tabs are the separators), so nothing is escaped. Ids
//! are given in order from 0 and never reused: a tag deleted and defined again gets a new one.
//! Every change is one transaction, on disk when it returns; opening reads no tag.
//!
//! Only this module calls redb, and nothing it takes or returns carries a redb type, so the
//! store is replaced by rewriting this module's private half (see docs/design.md).
//!
//! A directory written before (a `catalog.tsv` or `time_unit` file and no `catalog.redb`) is
//! refused, with a message naming the export and import that carry its data across.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};

use redb::{
    Database, ReadOnlyTable, ReadableDatabase, ReadableTable, ReadableTableMetadata,
    TableDefinition,
};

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

    /// The codec's name in the catalog.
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

    /// The unit's name: `s`, `ms`, `us` or `ns`, as the catalog and the options hold it.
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

    /// An error unless the catalog can hold this: no control characters anywhere, label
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
/// log's limit), and without control characters (the catalog's separators).
pub fn check_tag(tag: &str) -> Result<()> {
    if tag.is_empty() || tag.len() > u16::MAX as usize || tag.chars().any(char::is_control) {
        return Err(format!("not a valid tag name: {tag:?}").into());
    }
    Ok(())
}

/// The catalog's file in a data directory.
const FILE: &str = "catalog.redb";
/// The files that held the catalog and the time unit up to 0.3.
const OLD: [&str; 2] = ["catalog.tsv", "time_unit"];
const NAMES: TableDefinition<&str, u32> = TableDefinition::new("names");
const TAGS: TableDefinition<u32, &str> = TableDefinition::new("tags");
const META: TableDefinition<&str, &str> = TableDefinition::new("meta");

/// One definition for [`Catalog::define_all`]: a tag, its settings if they change, and its
/// metadata if it changes.
pub type Definition<'a> = (&'a str, Option<Settings>, Option<Metadata>);

/// The tags, their ids and settings, stored in a directory.
pub struct Catalog {
    db: Database,
    path: PathBuf,
    unit: Unit,
}

impl Catalog {
    /// Whether `dir` holds a catalog, this release's or an older one (which
    /// [`Catalog::open_in`] refuses). A data directory is new until it has one.
    pub fn exists(dir: &Path) -> bool {
        std::iter::once(FILE)
            .chain(OLD)
            .any(|f| dir.join(f).exists())
    }

    /// Opens the catalog in `dir`, creating the directory if needed; no catalog means no tags.
    /// Same as [`Catalog::open_in`] without a unit: the directory's own, milliseconds if new.
    pub fn open(dir: &Path) -> Result<Self> {
        Self::open_in(dir, None)
    }

    /// Opens the catalog in `dir`, creating the directory and the catalog if needed, and with
    /// it the directory's time unit (see the module's documentation). A new catalog is created
    /// in `unit`, milliseconds if `None`; the unit is on disk when this returns. An error
    /// naming both units if `unit` is given and the directory is in another: times are never
    /// converted. An error naming `vajradb-cli export` and `import` for a directory written by
    /// 0.3 or earlier, which this release does not open.
    pub fn open_in(dir: &Path, unit: Option<Unit>) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join(FILE);
        if !path.exists() && OLD.iter().any(|f| dir.join(f).exists()) {
            return Err(format!(
                "{}: a data directory written by VajraDB 0.3 or earlier, which this release does \
                 not open: export it with `vajradb-cli export --dir` of the release that wrote \
                 it, then `vajradb-cli import --dir` the export into a new directory with this \
                 one (see the changelog)",
                dir.display()
            )
            .into());
        }
        let db = Database::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        // Read only, so that opening an existing catalog leaves its file as it is.
        let stored = match db.begin_read()?.open_table(META) {
            Ok(meta) => meta.get("time_unit")?.map(|n| n.value().to_string()),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(e) => return Err(e.into()),
        };
        let stored = match stored {
            Some(name) => Some(
                Unit::from_name(&name)
                    .ok_or_else(|| format!("{}: no time unit {name:?}", path.display()))?,
            ),
            None => None,
        };
        let unit = match (stored, unit) {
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
            let txn = db.begin_write()?;
            let mut meta = txn.open_table(META)?;
            meta.insert("time_unit", unit.name())?;
            meta.insert("next_id", "0")?;
            drop(meta);
            txn.open_table(NAMES)?;
            txn.open_table(TAGS)?;
            txn.commit()?;
        }
        Ok(Catalog { db, path, unit })
    }

    /// The unit every timestamp in the directory is in.
    pub fn unit(&self) -> Unit {
        self.unit
    }

    /// `tag`'s settings, if it is in the catalog. Panics if the catalog's file cannot be read
    /// (a failed disk or a damaged file), as every read here does.
    pub fn get(&self, tag: &str) -> Option<Settings> {
        self.entry(tag).map(|e| e.1)
    }

    /// `tag`'s id, if it is in the catalog: given when it was defined, never reused.
    pub fn id(&self, tag: &str) -> Option<u32> {
        self.entry(tag).map(|e| e.0)
    }

    /// `tag`'s metadata, if it is in the catalog (empty if it has none).
    pub fn metadata(&self, tag: &str) -> Option<Metadata> {
        self.entry(tag).map(|e| e.2)
    }

    /// How many tags the catalog holds.
    pub fn len(&self) -> usize {
        let (names, _) = self.read();
        self.must(names.len()) as usize
    }

    /// Whether the catalog holds no tag.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every tag and its settings, by name.
    pub fn tags(&self) -> impl Iterator<Item = (String, Settings)> + '_ {
        self.tags_under("").map(|(t, s, _)| (t, s))
    }

    /// Every tag whose name starts with `prefix`, with its settings and metadata, by name: a
    /// range of the names, not a scan of every tag. The tags are as they were when it was
    /// called, whatever changes after.
    pub fn tags_under(
        &self,
        prefix: &str,
    ) -> impl Iterator<Item = (String, Settings, Metadata)> + '_ {
        let (names, tags) = self.read();
        let range = self.must(names.range_owned(prefix..));
        let prefix = prefix.to_string();
        // ponytail: a lookup in `tags` per name; one table keyed by name if scans of a
        // million tags show it.
        range
            .map(|r| {
                let (name, id) = self.must(r);
                (name.value().to_string(), id.value())
            })
            .take_while(move |(name, _)| name.starts_with(&prefix))
            .map(move |(name, id)| {
                let (_, s, m) = self.record(&tags, id);
                (name, s, m)
            })
    }

    /// Adds `tag` or changes its settings, keeping its metadata, and returns once the catalog
    /// is on disk. A tag already being written keeps its old settings until its next seal.
    pub fn set(&mut self, tag: &str, settings: Settings) -> Result<()> {
        self.define(tag, Some(settings), None)
    }

    /// Adds `tag` or changes it, and returns once the catalog is on disk: its settings if
    /// `settings` is given (else they stay), its metadata if `metadata` is given (else it
    /// stays; a new tag has none). A new tag gets the next id. An error, and nothing changed,
    /// for a tag not in the catalog without `settings`, or settings or metadata the catalog
    /// refuses.
    pub fn define(
        &mut self,
        tag: &str,
        settings: Option<Settings>,
        metadata: Option<Metadata>,
    ) -> Result<()> {
        self.define_all([(tag, settings, metadata)])
    }

    /// [`Catalog::define`] for each definition in turn, in one transaction: all of them on
    /// disk when it returns, or, on an error, none. A tag defined twice takes both, in order.
    pub fn define_all<'a>(&mut self, defs: impl IntoIterator<Item = Definition<'a>>) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut names = txn.open_table(NAMES)?;
            let mut tags = txn.open_table(TAGS)?;
            let mut meta = txn.open_table(META)?;
            for (tag, settings, metadata) in defs {
                check_tag(tag)?;
                let id = names.get(tag)?.map(|g| g.value());
                let old = match id {
                    Some(id) => Some(decode(
                        tags.get(id)?.ok_or("a tag without a record")?.value(),
                    )?),
                    None => None,
                };
                let settings = match (settings, &old) {
                    (Some(s), _) => s,
                    (None, Some(old)) => old.1,
                    (None, None) => return Err(format!("no tag {tag:?}").into()),
                };
                settings.check()?;
                let metadata = metadata.unwrap_or_else(|| old.map(|o| o.2).unwrap_or_default());
                metadata.check()?;
                let id = match id {
                    Some(id) => id,
                    None => {
                        let next = meta.get("next_id")?.map(|g| g.value().parse::<u64>());
                        let next = next.ok_or("no next_id")??;
                        let id = u32::try_from(next).map_err(|_| "no tag ids left")?;
                        meta.insert("next_id", (next + 1).to_string().as_str())?;
                        names.insert(tag, id)?;
                        id
                    }
                };
                tags.insert(id, encode(tag, &settings, &metadata).as_str())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Removes `tag` and returns once the catalog is on disk: `true` if it was there, `false`
    /// (and nothing written) if not. Its id is not given again. Its history is the archive's
    /// to hide ([`crate::archive::Archive::delete`]).
    pub fn remove(&mut self, tag: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let id = txn.open_table(NAMES)?.remove(tag)?.map(|g| g.value());
        let Some(id) = id else {
            return Ok(false); // the transaction is dropped, changing nothing
        };
        txn.open_table(TAGS)?.remove(id)?;
        txn.commit()?;
        Ok(true)
    }

    /// `tag`'s id, settings and metadata, if it is in the catalog.
    fn entry(&self, tag: &str) -> Option<(u32, Settings, Metadata)> {
        let (names, tags) = self.read();
        let id = self.must(names.get(tag))?.value();
        let (_, s, m) = self.record(&tags, id);
        Some((id, s, m))
    }

    /// The record of `id`, which `names` holds.
    fn record(
        &self,
        tags: &ReadOnlyTable<u32, &'static str>,
        id: u32,
    ) -> (String, Settings, Metadata) {
        let line = self.must(tags.get(id));
        let line = line.unwrap_or_else(|| self.failed(format!("no record of tag id {id}")));
        self.must(decode(line.value()))
    }

    /// The `names` and `tags` tables as they are now.
    fn read(
        &self,
    ) -> (
        ReadOnlyTable<&'static str, u32>,
        ReadOnlyTable<u32, &'static str>,
    ) {
        let tables = || -> std::result::Result<_, redb::Error> {
            let txn = self.db.begin_read()?;
            Ok((txn.open_table(NAMES)?, txn.open_table(TAGS)?))
        };
        self.must(tables())
    }

    fn must<T, E: Display>(&self, r: std::result::Result<T, E>) -> T {
        r.unwrap_or_else(|e| self.failed(e))
    }

    fn failed(&self, e: impl Display) -> ! {
        panic!("{}: {e}", self.path.display())
    }
}

/// A tag's record in the `tags` table (see the module's documentation).
fn encode(tag: &str, s: &Settings, m: &Metadata) -> String {
    // f64's Display prints the shortest text that reads back as the same number.
    let (codec, dev, step, gap) = (s.codec.name(), s.dev, s.step, s.max_gap);
    let mut line = format!("{tag}\t{codec}\t{dev}\t{step}\t{gap}");
    if !m.is_empty() {
        line += &format!("\t{}\t{}", m.description, m.unit);
        if m.stale_after != 0 {
            line += &format!("\t{}", m.stale_after);
        }
        for (k, v) in &m.labels {
            line += &format!("\t{k}={v}");
        }
    }
    line
}

/// A record [`encode`] wrote, checked as a definition is.
fn decode(line: &str) -> Result<(String, Settings, Metadata)> {
    let bad = || format!("not a tag's record: {line:?}");
    let fields: Vec<_> = line.split('\t').collect();
    let [tag, codec, dev, step, max_gap, ref rest @ ..] = fields[..] else {
        return Err(bad().into());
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
    Ok((tag.to_string(), settings, metadata))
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

    const LOSSLESS: Settings = Settings {
        codec: Codec::Lossless,
        dev: 0.0,
        step: 0.0,
        max_gap: 0,
    };

    const PLA: Settings = Settings {
        codec: Codec::Pla,
        dev: 0.5,
        step: 0.1,
        max_gap: 0,
    };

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
        c.set("plant/area1/TI-101", door).unwrap();
        c.set("plant/area1/FQ-200", LOSSLESS).unwrap();
        c.set("plant/area1/TI-101", Settings { dev: 0.5, ..door })
            .unwrap(); // a change
        drop(c);
        let mut c = Catalog::open(&dir).unwrap();
        assert_eq!(
            c.get("plant/area1/TI-101"),
            Some(Settings { dev: 0.5, ..door })
        );
        assert_eq!(c.get("plant/area1/FQ-200"), Some(LOSSLESS));
        assert_eq!(c.get("plant/area1/XX-999"), None);
        assert_eq!((c.tags().count(), c.len()), (2, 2));
        assert!(c.remove("plant/area1/FQ-200").unwrap());
        assert!(!c.remove("plant/area1/FQ-200").unwrap());
        drop(c);
        let mut c = Catalog::open(&dir).unwrap();
        assert_eq!(c.get("plant/area1/FQ-200"), None);
        c.set("plant/area1/FQ-200", LOSSLESS).unwrap();
        // Values come back exactly, such as 0.1 + 0.2 = 0.30000000000000004.
        c.set("odd", door).unwrap();
        drop(c);
        assert_eq!(
            Catalog::open(&dir).unwrap().get("odd").unwrap().dev,
            0.1 + 0.2
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ids_are_given_in_order_and_never_again() {
        let dir = temp_dir("ids");
        let mut c = Catalog::open(&dir).unwrap();
        for tag in ["b", "a", "c"] {
            c.set(tag, LOSSLESS).unwrap();
        }
        // A change keeps the id; a deleted tag's id is not given again, even to it.
        c.set("a", PLA).unwrap();
        c.define("a", None, Some(Metadata::default())).unwrap();
        assert!(c.remove("c").unwrap());
        c.set("c", LOSSLESS).unwrap();
        c.set("d", LOSSLESS).unwrap();
        drop(c);
        let mut c = Catalog::open(&dir).unwrap();
        let ids = ["b", "a", "c", "d"].map(|t| c.id(t));
        assert_eq!(ids, [Some(0), Some(1), Some(3), Some(4)]);
        assert_eq!(c.id("e"), None);
        c.set("e", LOSSLESS).unwrap();
        assert_eq!(c.id("e"), Some(5));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_batch_is_defined_whole_or_not_at_all() {
        let dir = temp_dir("batch");
        let mut c = Catalog::open(&dir).unwrap();
        c.set("kept", PLA).unwrap();
        let m = Metadata {
            unit: "bar".into(),
            ..Default::default()
        };
        // The last definition fails: none is written, and no id is used.
        let defs = [
            ("kept", Some(LOSSLESS), None),
            ("new", Some(PLA), Some(m.clone())),
            ("missing", None, Some(m.clone())),
        ];
        let e = c.define_all(defs.clone()).err().unwrap();
        assert!(e.to_string().contains("no tag \"missing\""), "{e}");
        assert_eq!((c.get("kept"), c.get("new"), c.len()), (Some(PLA), None, 1));
        // Without it, all of them; a tag twice in a batch takes both, in order.
        let mut defs = defs[..2].to_vec();
        defs.push(("new", None, Some(Metadata::default())));
        defs.push(("new", Some(LOSSLESS), None));
        c.define_all(defs).unwrap();
        drop(c);
        let c = Catalog::open(&dir).unwrap();
        assert_eq!(
            (c.get("kept"), c.get("new")),
            (Some(LOSSLESS), Some(LOSSLESS))
        );
        assert_eq!(c.metadata("new"), Some(Metadata::default()));
        assert_eq!(c.id("new"), Some(1));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tags_under_a_path_are_a_range_of_names() {
        let dir = temp_dir("under");
        let mut c = Catalog::open(&dir).unwrap();
        let tags = ["a", "a/x", "a/y/z", "a0", "a.b", "b/x", "a/"];
        c.define_all(tags.map(|t| (t, Some(LOSSLESS), None)))
            .unwrap();
        let under = |p| c.tags_under(p).map(|t| t.0).collect::<Vec<_>>();
        assert_eq!(under("a/"), ["a/", "a/x", "a/y/z"]);
        assert_eq!(under("a"), ["a", "a.b", "a/", "a/x", "a/y/z", "a0"]);
        assert_eq!(under("c"), Vec::<String>::new());
        assert_eq!(under("").len(), tags.len());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_bad_settings_and_tags() {
        let dir = temp_dir("reject");
        let mut c = Catalog::open(&dir).unwrap();
        for bad in [
            Settings { dev: -1.0, ..PLA },
            Settings {
                dev: f64::NAN,
                ..PLA
            },
            Settings { step: 1.5, ..PLA }, // more than 2 * dev
            Settings { max_gap: -1, ..PLA },
        ] {
            assert!(c.set("t", bad).is_err(), "{bad:?}");
        }
        for tag in ["", "a\tb", "a\nb"] {
            assert!(c.set(tag, PLA).is_err(), "{tag:?}");
        }
        assert_eq!(c.tags().count(), 0);
        assert!(c.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_directory_records_its_unit_and_reopens_with_it() {
        let dir = temp_dir("unit");
        assert!(!Catalog::exists(&dir));
        let c = Catalog::open_in(&dir, Some(Unit::Seconds)).unwrap();
        assert_eq!(c.unit(), Unit::Seconds);
        drop(c);
        assert!(Catalog::exists(&dir));
        // Reopened without a unit, or with the same one: still seconds, without a tag set.
        assert_eq!(Catalog::open(&dir).unwrap().unit(), Unit::Seconds);
        let c = Catalog::open_in(&dir, Some(Unit::Seconds)).unwrap();
        assert_eq!(c.unit(), Unit::Seconds);
        drop(c);
        // Another unit is refused, naming both.
        let e = Catalog::open_in(&dir, Some(Unit::Nanoseconds))
            .err()
            .unwrap();
        let e = e.to_string();
        assert!(e.contains("in s, not ns"), "{e}");
        // Without asking, a new directory is in milliseconds.
        let ms = temp_dir("unit-ms");
        assert_eq!(Catalog::open(&ms).unwrap().unit(), Unit::Milliseconds);
        assert_eq!(Catalog::open(&ms).unwrap().unit(), Unit::Milliseconds);
        for d in [dir, ms] {
            fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn an_older_directory_is_refused_naming_export_and_import() {
        for old in ["catalog.tsv", "time_unit"] {
            let dir = temp_dir("old");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(old), "t\tlossless\t0\t0\t0\n").unwrap();
            assert!(Catalog::exists(&dir));
            let e = Catalog::open(&dir).err().unwrap().to_string();
            assert!(e.contains("0.3 or earlier"), "{e}");
            assert!(
                e.contains("`vajradb-cli export --dir` of the release"),
                "{e}"
            );
            assert!(e.contains("`vajradb-cli import --dir`"), "{e}");
            // Nothing is written beside it.
            assert!(!dir.join(FILE).exists());
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn metadata_survives_a_restart_and_leaves_settings_alone() {
        let dir = temp_dir("metadata");
        let mut c = Catalog::open(&dir).unwrap();
        c.set("plant/area1/pump3/flow", PLA).unwrap();
        c.set("bare", PLA).unwrap();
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
        c.set("plant/area1/pump3/flow", Settings { dev: 1.0, ..PLA })
            .unwrap();
        // Only labels.
        let labels = Metadata {
            labels: m.labels.clone(),
            ..Default::default()
        };
        c.define("labels_only", Some(PLA), Some(labels.clone()))
            .unwrap();
        drop(c);
        let mut c = Catalog::open(&dir).unwrap();
        assert_eq!(c.metadata("plant/area1/pump3/flow"), Some(m.clone()));
        assert_eq!(c.get("plant/area1/pump3/flow").unwrap().dev, 1.0);
        assert_eq!(c.metadata("labels_only"), Some(labels));
        assert_eq!(c.metadata("bare"), Some(Metadata::default()));
        assert_eq!(c.metadata("nope"), None);
        // Refused: metadata without a tag, and what the catalog cannot hold.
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
        assert_eq!(c.metadata("bare"), Some(Metadata::default()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stale_after_is_metadata_kept_apart_from_labels() {
        let dir = temp_dir("stale");
        let mut c = Catalog::open(&dir).unwrap();
        let alone = Metadata {
            stale_after: 60_000,
            ..Default::default()
        };
        // A label key that is a number, where `stale_after` could be.
        let labelled = Metadata {
            stale_after: 5,
            labels: [("12".to_string(), "x".to_string())].into(),
            ..Default::default()
        };
        let label_only = Metadata {
            labels: [("12".to_string(), "x".to_string())].into(),
            ..Default::default()
        };
        c.define("alone", Some(LOSSLESS), Some(alone.clone()))
            .unwrap();
        c.define("labelled", Some(LOSSLESS), Some(labelled.clone()))
            .unwrap();
        c.define("label_only", Some(LOSSLESS), Some(label_only.clone()))
            .unwrap();
        let bad = Metadata {
            stale_after: -1,
            ..Default::default()
        };
        assert!(c.define("alone", None, Some(bad)).is_err());
        drop(c);
        let c = Catalog::open(&dir).unwrap();
        assert_eq!(c.metadata("alone"), Some(alone));
        assert_eq!(c.metadata("labelled"), Some(labelled));
        assert_eq!(c.metadata("label_only"), Some(label_only));
        // Stale: no value, or a value older than now - age.
        assert!(Metadata::is_stale(None, 100, 10));
        assert!(Metadata::is_stale(Some(89), 100, 10));
        assert!(!Metadata::is_stale(Some(90), 100, 10));
        assert!(!Metadata::is_stale(Some(i64::MIN), i64::MIN, i64::MAX));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn records_read_back_as_written() {
        let m = Metadata {
            description: "d".into(),
            unit: String::new(),
            labels: [("k".to_string(), "v=w".to_string())].into(),
            stale_after: 7,
        };
        for (s, m) in [(PLA, Metadata::default()), (LOSSLESS, m)] {
            let line = encode("p/t", &s, &m);
            assert_eq!(decode(&line).unwrap(), ("p/t".to_string(), s, m));
        }
        assert_eq!(
            encode("bare", &PLA, &Metadata::default()),
            "bare\tpla\t0.5\t0.1\t0"
        );
        for bad in [
            "t\tpla\t0.5\t0.1",
            "t\tzip\t1\t0\t0",
            "t\tpla\t1\t0\t0\t\t\tsoon",
        ] {
            assert!(decode(bad).is_err(), "{bad:?}");
        }
    }
}
