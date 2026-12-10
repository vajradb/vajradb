//! Files and folders the data directory's owner did not write are left alone
//! (docs/user/data-on-disk.md): unknown names at the top level and in `archive/`, some shaped
//! like the archive's own, survive opening, writing, sealing, late readings, a compaction, a
//! deleted tag, a purge and reopening, and do not stop the directory from opening.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use vajradb::archive::Archive;
use vajradb::catalog::{Catalog, Codec, Settings};
use vajradb::file::Format;
use vajradb::query::Series;
use vajradb::snapshot::{GOOD, Snapshot};

/// Files planted before the directory is first opened, by path under it, with their contents.
const PLANTED: [&str; 11] = [
    "notes.txt",
    "backup/catalog.tsv",
    "backup/archive/0123456789abcdef.vortex",
    "catalog.tsv.bak",
    "archive/notes.vortex",
    "archive/README",
    "archive/readme.tmp",
    "archive/0123.vortex",
    "archive/0123456789ABCDEF.summary.parquet",
    "archive/export.parquet/x.summary.parquet",
    "archive/export.parquet/y.tmp",
];

/// Every file under `dir` whose path is in [`PLANTED`], with its contents.
fn planted(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    PLANTED
        .iter()
        .filter_map(|p| Some((p.to_string(), fs::read(dir.join(p)).ok()?)))
        .collect()
}

/// Opens the data directory as the server does.
fn open(dir: &Path) -> (Arc<RwLock<Catalog>>, Archive, Snapshot) {
    let catalog = Arc::new(RwLock::new(Catalog::open(dir).unwrap()));
    let archive = Archive::open(&dir.join("archive"), Format::Vortex).unwrap();
    let sealed: Vec<_> = (catalog.read().unwrap().tags())
        .filter_map(|(tag, _)| Some((tag.to_string(), archive.summaries(tag).last()?.last)))
        .collect();
    let lookup = catalog.clone();
    let snapshot = Snapshot::open(
        &dir.join("snapshot"),
        move |tag| lookup.read().unwrap().get(tag),
        sealed,
    )
    .unwrap();
    (catalog, archive, snapshot)
}

fn seal(snapshot: &mut Snapshot, archive: &mut Archive) {
    snapshot.seal(|blocks| archive.write(blocks)).unwrap();
}

#[test]
fn unknown_files_are_left_alone() {
    let dir: PathBuf = std::env::temp_dir().join(format!("vajradb-unknown-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for (i, p) in PLANTED.iter().enumerate() {
        let path = dir.join(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("not VajraDB's {i}\n")).unwrap();
    }
    fs::create_dir_all(dir.join("archive/empty")).unwrap();
    let before = planted(&dir);
    assert_eq!(before.len(), PLANTED.len());

    let lossless = Settings {
        codec: Codec::Lossless,
        dev: 0.0,
        step: 0.0,
        max_gap: 0,
    };
    let (catalog, mut archive, mut snapshot) = open(&dir);
    for tag in ["a", "b"] {
        catalog.write().unwrap().set(tag, lossless).unwrap();
    }
    let points: Vec<_> = (0..100)
        .flat_map(|t| [("a", (t * 10, t as f64), GOOD), ("b", (t * 10, 1.0), GOOD)])
        .collect();
    snapshot.write(&points).unwrap();
    seal(&mut snapshot, &mut archive);
    // Late readings, sealed into a late file, then compacted into the data files.
    snapshot.write(&[("a", (55, 0.5), GOOD)]).unwrap();
    seal(&mut snapshot, &mut archive);
    assert_eq!(archive.late_files(), 1);
    archive.compact(|_| Some(Codec::Lossless)).unwrap();
    assert_eq!(archive.late_files(), 0);
    // Delete a tag, as the server does.
    seal(&mut snapshot, &mut archive);
    archive.delete("b").unwrap();
    snapshot.forget("b").unwrap();
    catalog.write().unwrap().remove("b").unwrap();
    snapshot.write(&[("a", (1000, 7.0), GOOD)]).unwrap();
    drop((catalog, archive, snapshot));
    assert_eq!(planted(&dir), before);

    let (catalog, mut archive, mut snapshot) = open(&dir);
    assert!(catalog.read().unwrap().get("b").is_none());
    seal(&mut snapshot, &mut archive);
    let series = Series::of(&archive, &snapshot, "a", Codec::Lossless, 0, 2000).unwrap();
    assert_eq!(series.points.len(), 102);
    assert!(series.points.contains(&(55, 0.5)));
    assert!(dir.join("archive/empty").is_dir());
    assert_eq!(planted(&dir), before);
    // Purged: the deleted tag's history goes, the planted files stay.
    assert_eq!(
        archive.purge(|_| Some(Codec::Lossless)).unwrap().tags.len(),
        1
    );
    assert!(!dir.join("archive/deleted").exists());
    assert_eq!(planted(&dir), before);
    drop((catalog, archive, snapshot));
    assert_eq!(planted(&dir), before);
    fs::remove_dir_all(&dir).unwrap();
}
