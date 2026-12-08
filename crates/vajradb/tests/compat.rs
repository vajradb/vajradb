//! Data directories written by 0.1 open in later releases (the versioning policy in
//! docs/design.md): `fixtures/data-0.1` is a small data directory written by 0.1, and this test
//! opens a copy as the server does and reads every reading back within its tag's bound.
//!
//! The fixture holds three tags (swinging door, deadband, lossless), an archive file in each
//! format, a Bad stretch, late readings sealed and unsealed, and readings left in the
//! write-ahead log. `write_fixture` writes it; until 0.1.0 is released, regenerate it whenever
//! the on-disk format changes:
//!
//! ```sh
//! cargo test -p vajradb --test compat -- --ignored write_fixture
//! ```
//!
//! Once 0.1.0 is released, the fixture is never regenerated: a release that cannot open it
//! breaks the policy. A later format gets a fixture of its own next to it.

use std::fs;
use std::path::{Path, PathBuf};

use vajradb::archive::Archive;
use vajradb::catalog::{Catalog, Codec, Settings, Unit};
use vajradb::file::Format;
use vajradb::query::{self, Series};
use vajradb::snapshot::{GOOD, Quality, Snapshot, is_bad};

const BAD: Quality = 0x8000_0000;

/// The tags and their settings.
const TAGS: [(&str, Settings); 3] = [
    (
        "pump/flow",
        Settings {
            codec: Codec::SwingingDoor,
            dev: 0.5,
            step: 0.1,
            max_gap: 0,
        },
    ),
    (
        "pump/state",
        Settings {
            codec: Codec::Deadband,
            dev: 0.5,
            step: 0.1,
            max_gap: 500,
        },
    ),
    (
        "pump/temp",
        Settings {
            codec: Codec::Lossless,
            dev: 0.0,
            step: 0.0,
            max_gap: 0,
        },
    ),
];

/// One reading: tag, time, value, quality.
type Reading = (&'static str, i64, f64, Quality);

/// The readings written in each phase: the first sealed into Vortex, the second into
/// Parquet, the third left in the write-ahead log. One reading every 10 time units per tag.
fn phase(n: usize) -> Vec<Reading> {
    let range = [0..100, 100..200, 200..250][n].clone();
    let mut readings = Vec::new();
    for i in range {
        let t = 10 * i as i64;
        let noise = (i * 7919 % 13) as f64 * 0.05;
        let (flow, q) = match i {
            40..45 => (0.0, BAD),
            _ => (50.0 + 10.0 * (t as f64 / 70.0).sin() + noise, GOOD),
        };
        readings.push(("pump/flow", t, flow, q));
        readings.push(("pump/state", t, ((i / 20) % 3) as f64, GOOD));
        readings.push((
            "pump/temp",
            t,
            20.0 + i as f64 * 0.013 + 1e-9 * (i % 7) as f64,
            GOOD,
        ));
    }
    readings
}

/// The late readings written in each phase: kept exactly, at times with no other reading.
fn late(n: usize) -> Vec<Reading> {
    match n {
        1 => vec![("pump/flow", 25, 51.0, GOOD)],
        2 => vec![("pump/temp", 15, 99.125, GOOD)],
        _ => vec![],
    }
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/data-0.1")
}

/// Opens the data directory as the server does: catalog, archive (new files in `format`),
/// then the snapshot with each tag's last sealed point.
fn open(dir: &Path, format: Format) -> (Catalog, Archive, Snapshot) {
    let catalog = Catalog::open(dir).unwrap();
    let archive = Archive::open(&dir.join("archive"), format).unwrap();
    let sealed: Vec<_> = catalog
        .tags()
        .filter_map(|(tag, _)| Some((tag.to_string(), archive.summaries(tag).last()?.last)))
        .collect();
    let settings: Vec<_> = catalog.tags().map(|(t, s)| (t.to_string(), s)).collect();
    let lookup = move |tag: &str| settings.iter().find(|(t, _)| t == tag).map(|(_, s)| *s);
    let snapshot = Snapshot::open(&dir.join("snapshot"), lookup, sealed).unwrap();
    (catalog, archive, snapshot)
}

fn write(snapshot: &mut Snapshot, readings: &[Reading]) {
    let points: Vec<_> = readings
        .iter()
        .map(|&(tag, t, v, q)| (tag, (t, v), q))
        .collect();
    snapshot.write(&points).unwrap();
}

/// Writes `fixtures/data-0.1` afresh.
#[test]
#[ignore = "writes the fixture; see the module docs"]
fn write_fixture() {
    let dir = fixture();
    let _ = fs::remove_dir_all(&dir);
    {
        let _lock = vajradb::lock(&dir).unwrap();
        let mut catalog = Catalog::open_in(&dir, Some(Unit::Milliseconds)).unwrap();
        for (tag, settings) in TAGS {
            catalog.set(tag, settings).unwrap();
        }
        drop(catalog);
        for (n, format) in [
            (0, Format::Vortex),
            (1, Format::Parquet),
            (2, Format::Vortex),
        ] {
            let (_, mut archive, mut snapshot) = open(&dir, format);
            write(&mut snapshot, &phase(n));
            write(&mut snapshot, &late(n));
            if n < 2 {
                snapshot.seal(|blocks| archive.write(blocks)).unwrap();
            }
        }
    }
    fs::remove_file(dir.join("lock")).unwrap();
}

/// Checks that every reading in `readings` reads back from `series`: within `dev`, exactly
/// for a lossless tag, and without a value where it was Bad.
fn check(series: &Series, settings: Settings, readings: &[Reading]) {
    for &(tag, t, v, q) in readings {
        let (got, _) = series
            .at(t)
            .unwrap_or_else(|| panic!("{tag} at {t}: nothing"));
        if is_bad(q) {
            assert_eq!(got, None, "{tag} at {t}: Bad, so no value");
        } else if settings.codec == Codec::Lossless {
            assert_eq!(got.map(f64::to_bits), Some(v.to_bits()), "{tag} at {t}");
        } else {
            let got = got.unwrap_or_else(|| panic!("{tag} at {t}: no value"));
            assert!(
                (got - v).abs() <= settings.dev + 1e-9,
                "{tag} at {t}: {got}, not {v}"
            );
        }
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

#[test]
fn a_0_1_data_directory_opens() {
    // Opening writes (a torn log tail is cut, crash leftovers removed): work on a copy.
    let dir = std::env::temp_dir().join(format!("vajradb-compat-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    copy_dir(&fixture(), &dir);
    let _lock = vajradb::lock(&dir).unwrap();
    let (catalog, mut archive, mut snapshot) = open(&dir, Format::Vortex);
    // The fixture records its unit; a directory from before units opens as milliseconds too.
    assert!(fixture().join("time_unit").exists());
    assert_eq!(catalog.unit(), Unit::Milliseconds);

    let mut tags: Vec<_> = catalog.tags().map(|(t, s)| (t.to_string(), s)).collect();
    tags.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(tags, TAGS.map(|(t, s)| (t.to_string(), s)));

    let sealed: Vec<_> = [0, 1].into_iter().flat_map(phase).collect();
    let all: Vec<_> = [0, 1, 2].into_iter().flat_map(phase).collect();
    let lates: Vec<_> = [1, 2].into_iter().flat_map(late).collect();
    for sealing in [false, true] {
        if sealing {
            // As the server does at its first seal or on stopping: then the newest stretch,
            // open until now, is bounded too.
            snapshot.seal(|blocks| archive.write(blocks)).unwrap();
        }
        for (tag, settings) in TAGS {
            let series =
                Series::of(&archive, &snapshot, tag, settings.codec, i64::MIN, i64::MAX).unwrap();
            let of_tag = |r: &[Reading]| -> Vec<Reading> {
                r.iter().filter(|r| r.0 == tag).copied().collect()
            };
            check(
                &series,
                settings,
                &of_tag(if sealing { &all } else { &sealed }),
            );
            for (_, t, v, _) in of_tag(&lates) {
                assert_eq!(series.at(t), Some((Some(v), GOOD)), "{tag}: late at {t}");
            }
            // Plot and time-weighted from 0.1's summaries (without the times of min and
            // max: plot reads those blocks) answer as the points do.
            for (start, end) in [(0, 2490), (5, 1995), (1000, 1990), (i64::MIN, i64::MAX)] {
                let codec = settings.codec;
                for intervals in [1, 7, 100] {
                    let plot = query::plot(&archive, &snapshot, tag, codec, start, end, intervals);
                    assert_eq!(plot.unwrap(), series.plot(start, end, intervals), "{tag}");
                }
                let (i, d) =
                    query::time_weighted(&archive, &snapshot, tag, codec, start, end).unwrap();
                let (expected, duration) = series.time_weighted(start, end);
                assert_eq!(d, duration, "{tag}");
                assert!(
                    (i - expected).abs() <= 1e-12 * expected.abs().max(1.0),
                    "{tag}"
                );
            }
            let (_, t, v, q) = *of_tag(&all).last().unwrap();
            assert_eq!(
                snapshot.current(tag),
                Some(((t, v), q)),
                "{tag}: current value"
            );
        }
    }
    drop(_lock);
    fs::remove_dir_all(&dir).unwrap();
}
