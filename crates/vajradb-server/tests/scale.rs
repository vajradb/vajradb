//! How VajraDB behaves with many tags (docs/scale.md): ignored, run by hand with
//!
//! ```sh
//! cargo test --release -p vajradb-server --test scale -- --ignored --nocapture
//! ```
//!
//! For each size (`VAJRADB_SCALE_SIZES`, default `10000,100000,1000000`) it runs this test
//! binary twice as a child, so each phase's peak memory is its own: `build` defines the tags,
//! writes a reading to every tag and seals, 64 times, then merges, through the core library;
//! `serve` opens the directory as the server does ([`Server::open`]) and browses, searches and
//! queries it over HTTP. Each child prints `scale <step> <seconds> <rss MB> <peak MB>` lines
//! (memory from `/proc/self/status`, Linux), which the parent gathers into a table. Tags are
//! defined one by one only up to `VAJRADB_SCALE_ONE_BY_ONE` tags (default 10000): today's
//! catalog rewrites its file on every change. Directories go under `VAJRADB_SCALE_DIR`
//! (default the target directory, on disk rather than a tmpfs) and are removed after.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

use vajradb::archive::{self, Archive, Kind};
use vajradb::catalog::{Catalog, Codec, Settings};
use vajradb::file::Format;
use vajradb::snapshot::{GOOD, Snapshot};
use vajradb_server::{Config, Server};

const SEALS: usize = 64;

/// The `i`th tag: 100 tags to a unit, 100 units to an area, `plant/aAAA/uUU/tTT`.
fn tag(i: usize) -> String {
    format!(
        "plant/a{:03}/u{:02}/t{:02}",
        i / 10_000,
        i / 100 % 100,
        i % 100
    )
}

fn settings() -> Settings {
    Settings {
        codec: Codec::SwingingDoor,
        dev: 0.01,
        step: 0.01,
        max_gap: 0,
    }
}

/// VmRSS and VmHWM from `/proc/self/status`, in MB.
fn memory() -> (f64, f64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let kb = |key: &str| -> f64 {
        let line = status.lines().find(|l| l.starts_with(key)).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    };
    (kb("VmRSS:") / 1024.0, kb("VmHWM:") / 1024.0)
}

/// Prints `step`'s time since `start` and the memory now, for the parent.
fn report(step: &str, start: Instant) {
    let secs = start.elapsed().as_secs_f64();
    let (rss, peak) = memory();
    println!("scale {step} {secs:.4} {rss:.0} {peak:.0}");
}

#[test]
#[ignore]
fn scale() {
    let sizes = std::env::var("VAJRADB_SCALE_SIZES").unwrap_or("10000,100000,1000000".into());
    let root = std::env::var("VAJRADB_SCALE_DIR").map_or_else(
        |_| PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("scale"),
        PathBuf::from,
    );
    let mut table =
        String::from("| step | tags | seconds | RSS MB | peak MB |\n|---|---|---|---|---|\n");
    for n in sizes.split(',') {
        let dir = root.join(n);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for phase in ["build", "serve"] {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "scale_child", "--ignored", "--nocapture"])
                .env("VAJRADB_SCALE_PHASE", phase)
                .env("VAJRADB_SCALE_N", n)
                .env("VAJRADB_SCALE_AT", &dir)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            for line in BufReader::new(child.stdout.take().unwrap()).lines() {
                let line = line.unwrap();
                if let Some(rest) = line.strip_prefix("scale ") {
                    let f: Vec<_> = rest.split(' ').collect();
                    let row = format!("| {} | {n} | {} | {} | {} |", f[0], f[1], f[2], f[3]);
                    println!("{row}");
                    table += &row;
                    table.push('\n');
                } else if !line.is_empty() {
                    println!("{line}");
                }
            }
            assert!(
                child.wait().unwrap().success(),
                "{phase} at {n} tags failed"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    println!("\n{table}");
}

#[test]
#[ignore]
fn scale_child() {
    let Ok(phase) = std::env::var("VAJRADB_SCALE_PHASE") else {
        return; // only run by `scale`
    };
    let n: usize = std::env::var("VAJRADB_SCALE_N").unwrap().parse().unwrap();
    let dir = PathBuf::from(std::env::var("VAJRADB_SCALE_AT").unwrap());
    match phase.as_str() {
        "build" => build(n, &dir),
        _ => serve(n, &dir),
    }
}

/// Defines `n` tags, writes a reading to each and seals, [`SEALS`] times (once if a seal's
/// file is too large to be merged), then merges, as the server does.
fn build(n: usize, dir: &Path) {
    let one_by_one: usize =
        std::env::var("VAJRADB_SCALE_ONE_BY_ONE").map_or(10_000, |s| s.parse().unwrap());
    if n <= one_by_one {
        let apart = dir.join("one-by-one");
        let mut catalog = Catalog::open(&apart).unwrap();
        let start = Instant::now();
        for i in 0..n {
            catalog.set(&tag(i), settings()).unwrap();
        }
        report("define_one_by_one", start);
        std::fs::remove_dir_all(&apart).unwrap();
    }
    // ponytail: no batch definition in today's catalog, so the file is written whole, as one
    // would be; the "after" run uses the catalog's batch instead.
    let start = Instant::now();
    let mut text = String::new();
    for i in 0..n {
        text += &format!("{}\tswinging_door\t0.01\t0.01\t0\n", tag(i));
    }
    std::fs::write(dir.join("catalog.tsv"), text).unwrap();
    report("define_batch_file", start);

    let start = Instant::now();
    let catalog = Arc::new(Catalog::open(dir).unwrap());
    let mut archive = Archive::open(&dir.join("archive"), Format::Vortex).unwrap();
    let lookup = catalog.clone();
    let mut snapshot = Snapshot::open(&dir.join("snapshot"), move |t| lookup.get(t), []).unwrap();
    report("build_open_empty", start);

    let names: Vec<String> = (0..n).map(tag).collect();
    let (mut writes, mut seals) = (0.0, 0.0);
    let mut rounds = SEALS;
    let mut r = 0;
    while r < rounds {
        let batch: Vec<_> = (names.iter().enumerate())
            .map(|(i, t)| {
                (
                    t.as_str(),
                    (r as i64 * 1000, ((i + r) as f64 * 0.1).sin() * 10.0),
                    GOOD,
                )
            })
            .collect();
        let start = Instant::now();
        snapshot.write(&batch).unwrap();
        writes += start.elapsed().as_secs_f64();
        if r == 0 {
            report("write_batch", start);
        }
        let start = Instant::now();
        snapshot
            .seal(|blocks| archive.write_unmerged(blocks))
            .unwrap();
        seals += start.elapsed().as_secs_f64();
        if r == 0 {
            report("seal", start);
            // The archive merges only files under 512 KiB (`SMALL` in archive.rs).
            let largest = data_files(&dir.join("archive")).into_iter().max().unwrap();
            println!("seal file: {} KiB", largest / 1024);
            if largest >= 512 * 1024 {
                rounds = 1;
            }
        }
        r += 1;
    }
    let (rss, peak) = memory();
    println!(
        "scale write_mean_of_{rounds} {:.4} {rss:.0} {peak:.0}",
        writes / rounds as f64
    );
    println!(
        "scale seal_mean_of_{rounds} {:.4} {rss:.0} {peak:.0}",
        seals / rounds as f64
    );
    println!(
        "summaries in memory: {} MB",
        archive.summary_bytes() / (1 << 20)
    );

    let start = Instant::now();
    match archive.merging().unwrap() {
        Some(change) => {
            archive.apply(change).unwrap();
            report("merge", start);
        }
        None => println!("merge: nothing to merge"),
    }
    println!(
        "summaries in memory: {} MB",
        archive.summary_bytes() / (1 << 20)
    );
    report("build_end", Instant::now());
}

/// The sizes of the data files in `dir`.
fn data_files(dir: &Path) -> Vec<u64> {
    (std::fs::read_dir(dir).unwrap())
        .map(|e| e.unwrap())
        .filter(|e| archive::kind(e.file_name().to_str().unwrap()) == Some(Kind::Data))
        .map(|e| e.metadata().unwrap().len())
        .collect()
}

/// Opens the directory as the server does, then browses, searches and queries over HTTP.
fn serve(n: usize, dir: &Path) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let config = Config {
        dir: dir.into(),
        listen: "127.0.0.1:0".into(),
        ..Config::default()
    };
    let start = Instant::now();
    let server = runtime.block_on(Server::open(config)).unwrap();
    report("open", start);
    let base = format!("http://{}", server.addr());
    std::thread::spawn(move || runtime.block_on(server.serve()).unwrap());

    let agent: ureq::Agent = ureq::Agent::config_builder().build().into();
    let get = |step: &str, path: &str| -> serde_json::Value {
        let start = Instant::now();
        let mut answer = agent.get(format!("{base}{path}")).call().unwrap();
        let body = answer.body_mut().read_to_string().unwrap();
        report(step, start);
        serde_json::from_str::<serde_json::Value>(&body).unwrap()
    };
    let end = (SEALS as i64 - 1) * 1000;
    let root = get("browse_root", "/browse?path=plant");
    let leaf = get("browse_unit", "/browse?path=plant%2Fa000%2Fu00");
    assert_eq!(root["paths"].as_array().unwrap().len(), n.div_ceil(10_000));
    assert_eq!(leaf["tags"].as_array().unwrap().len(), 100);
    let found = get("search_some", "/tags?search=u00%2Ft07&limit=1000");
    assert_eq!(found["tags"].as_array().unwrap().len(), n.div_ceil(10_000));
    let none = get("search_none", "/tags?search=nowhere&limit=1000");
    assert_eq!(none["tags"].as_array().unwrap().len(), 0);
    let one = tag(n / 2).replace('/', "%2F");
    get(
        "recorded_one",
        &format!("/recorded?tag={one}&start=0&end={end}"),
    );
    get(
        "interpolated_one",
        &format!("/interpolated?tag={one}&start=0&end={end}&interval=1000"),
    );
    let tags: String = (0..100)
        .map(|i| format!("&tag={}", tag(i * n / 100).replace('/', "%2F")))
        .collect();
    let wide = get(
        "wide_100",
        &format!("/wide?start=0&end={end}&interval=1000{tags}"),
    );
    assert_eq!(wide.as_array().unwrap().len(), SEALS);
    report("serve_end", Instant::now());
}
