//! The catalog subsystem: the tags and each tag's storage settings, kept durably.
//!
//! The catalog lives in one text file, `catalog.tsv`, one tag per line: the tag, its codec,
//! `dev`, `step` and `max_gap`, separated by tabs (a line without `max_gap`, as written before
//! it existed, means 0). It is readable and editable by hand, and rewritten
//! whole and atomically (a synced temporary file, then a rename) on every change.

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
    tags: BTreeMap<String, Settings>,
}

impl Catalog {
    /// Opens the catalog in `dir`, creating the directory if needed; no file means no tags.
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join("catalog.tsv");
        let mut tags = BTreeMap::new();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        for (i, line) in text.lines().enumerate() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let bad = || {
                format!(
                    "{}:{}: expected tag, codec, dev, step[, max_gap]",
                    path.display(),
                    i + 1
                )
            };
            let (tag, codec, dev, step, max_gap) = match line.split('\t').collect::<Vec<_>>()[..] {
                [tag, codec, dev, step] => (tag, codec, dev, step, "0"),
                [tag, codec, dev, step, max_gap] => (tag, codec, dev, step, max_gap),
                _ => return Err(bad().into()),
            };
            let settings = Settings {
                codec: Codec::from_name(codec).ok_or_else(bad)?,
                dev: dev.parse().map_err(|_| bad())?,
                step: step.parse().map_err(|_| bad())?,
                max_gap: max_gap.parse().map_err(|_| bad())?,
            };
            check_tag(tag)?;
            settings.check()?;
            tags.insert(tag.to_string(), settings);
        }
        Ok(Catalog { path, tags })
    }

    /// `tag`'s settings, if it is in the catalog.
    pub fn get(&self, tag: &str) -> Option<Settings> {
        self.tags.get(tag).copied()
    }

    /// Every tag and its settings, by name.
    pub fn tags(&self) -> impl Iterator<Item = (&str, Settings)> {
        self.tags.iter().map(|(t, s)| (t.as_str(), *s))
    }

    /// Adds `tag` or changes its settings, and returns once the catalog is on disk. A tag
    /// already being written keeps its old settings until its next seal.
    pub fn set(&mut self, tag: &str, settings: Settings) -> Result<()> {
        check_tag(tag)?;
        settings.check()?;
        let old = self.tags.insert(tag.to_string(), settings);
        if let Err(e) = self.save() {
            match old {
                Some(old) => self.tags.insert(tag.to_string(), old),
                None => self.tags.remove(tag),
            };
            return Err(e);
        }
        Ok(())
    }

    // ponytail: rewrites the whole file per change; fine to tens of thousands of tags, an
    // append-only log if tags are added at a high rate.
    fn save(&self) -> Result<()> {
        let mut text = String::from("# tag\tcodec\tdev\tstep\tmax_gap\n");
        for (tag, s) in &self.tags {
            // f64's Display prints the shortest text that reads back as the same number.
            let (codec, dev, step, gap) = (s.codec.name(), s.dev, s.step, s.max_gap);
            text += &format!("{tag}\t{codec}\t{dev}\t{step}\t{gap}\n");
        }
        let tmp = self.path.with_extension("tsv.tmp");
        let mut f = File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, &self.path)?;
        #[cfg(unix)]
        File::open(self.path.parent().unwrap())?.sync_all()?;
        Ok(())
    }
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
        let c = Catalog::open(&dir).unwrap();
        assert_eq!(
            c.get("plant/area1/TI-101"),
            Some(Settings { dev: 0.5, ..door })
        );
        assert_eq!(c.get("plant/area1/FQ-200"), Some(exact));
        assert_eq!(c.get("plant/area1/XX-999"), None);
        assert_eq!(c.tags().count(), 2);
        // Values come back exactly, such as 0.1 + 0.2 = 0.30000000000000004.
        let mut c = c;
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
            err.ends_with("catalog.tsv:2: expected tag, codec, dev, step[, max_gap]"),
            "{err}"
        );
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
