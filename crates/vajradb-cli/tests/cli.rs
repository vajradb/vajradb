//! Runs `vajradb-cli` against the server binary: imports CSV series, reads them back through
//! the server, exports every tag and checks the export bit for bit; imports into and exports
//! from a data directory offline, refused while a server holds it; compacts one offline;
//! deletes a tag offline and purges deleted tags' history, through a kill;
//! inspects archive files; runs the benchmark on a CSV; makes tokens and
//! imports and exports through a server that requires them, over HTTPS.
//!
//! Needs `vajradb-server` built next to `vajradb-cli`, as `cargo test` at the workspace root
//! does (its own tests need it).
#![cfg(unix)]

#[path = "../../../tests/first_lines.rs"]
mod first_lines;
use first_lines::first_lines;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use arrow_array::{
    Array, Float64Array, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt32Array,
};
use serde_json::{Value, json};
use vajradb::catalog::{Catalog, Codec, Unit};
use vajradb::codec::interpolate;

struct Server {
    child: Child,
    addr: String,
}

impl Server {
    fn start(dir: &Path) -> Server {
        Server::start_with(dir, &[])
    }

    fn start_with(dir: &Path, args: &[&str]) -> Server {
        let exe = Path::new(env!("CARGO_BIN_EXE_vajradb-cli"))
            .with_file_name(format!("vajradb-server{}", std::env::consts::EXE_SUFFIX));
        assert!(
            exe.exists(),
            "{} missing: run `cargo build -p vajradb-server` first",
            exe.display()
        );
        let mut child = Command::new(exe)
            .args(["--dir", dir.to_str().unwrap(), "--listen", "127.0.0.1:0"])
            .args(args)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let line = first_lines(&mut child, 1).remove(0);
        let addr = line.trim().strip_prefix("listening on ").unwrap().into();
        Server { child, addr }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn send(&self, method: &str, path: &str, body: &str) -> String {
        let mut s = TcpStream::connect(&self.addr).unwrap();
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.addr,
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        s.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head[9..12].starts_with('2'), "{method} {path}: {answer}");
        body.to_string()
    }

    /// Stops it with SIGTERM, which seals, and waits for a clean exit.
    fn stop(mut self) {
        let pid = self.child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .unwrap()
                .success()
        );
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs the CLI; returns whether it succeeded, and its output and errors.
fn cli(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_vajradb-cli"))
        .args(args)
        .env_remove("VAJRADB_TOKEN")
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status.success(), text)
}

fn ok(args: &[&str]) -> String {
    let (success, text) = cli(args);
    assert!(success, "{args:?}: {text}");
    text
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("vajradb-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes `points` as a CSV file with a header, and returns its path.
fn csv(dir: &Path, name: &str, points: &[(i64, f64)]) -> String {
    let mut text = String::from("time,value\n");
    for (t, v) in points {
        text += &format!("{t},{v:?}\n");
    }
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path.to_str().unwrap().to_string()
}

/// (tag, t, value bits, quality) rows of an exported CSV file.
fn read_csv(path: &Path) -> Vec<(String, i64, u64, u32)> {
    let text = std::fs::read_to_string(path).unwrap();
    let mut lines = text.lines();
    let header = lines.next().unwrap();
    assert!(
        ["s", "ms", "us", "ns"]
            .iter()
            .any(|u| header == format!("tag,t_{u},value,quality")),
        "{header}"
    );
    lines
        .map(|line| {
            let (tag, rest) = match line.strip_prefix('"') {
                Some(quoted) => {
                    let (tag, rest) = quoted.split_once("\",").unwrap();
                    (tag.replace("\"\"", "\""), rest)
                }
                None => {
                    let (tag, rest) = line.split_once(',').unwrap();
                    (tag.to_string(), rest)
                }
            };
            let f: Vec<&str> = rest.split(',').collect();
            let v: f64 = f[1].parse().unwrap();
            (
                tag,
                f[0].parse().unwrap(),
                v.to_bits(),
                f[2].parse().unwrap(),
            )
        })
        .collect()
}

/// The same rows from an exported Parquet file.
fn read_parquet(path: &Path) -> Vec<(String, i64, u64, u32)> {
    let batch = vajradb::file::read_parquet(std::fs::read(path).unwrap()).unwrap();
    let col = |name| batch.column_by_name(name).unwrap().as_any();
    let tag = col("tag").downcast_ref::<StringArray>().unwrap();
    let t = times(batch.column_by_name("t").unwrap().as_ref()).1;
    let v = col("value").downcast_ref::<Float64Array>().unwrap();
    let q = col("quality").downcast_ref::<UInt32Array>().unwrap();
    (0..batch.num_rows())
        .map(|i| {
            let tag = tag.value(i).to_string();
            (tag, t[i], v.value(i).to_bits(), q.value(i))
        })
        .collect()
}

/// The unit and values of an exported Parquet file's `t` column, a UTC timestamp.
fn times(t: &dyn Array) -> (&'static str, Vec<i64>) {
    let any = t.as_any();
    let (unit, tz, values) = if let Some(t) = any.downcast_ref::<TimestampSecondArray>() {
        ("s", t.timezone(), t.values().to_vec())
    } else if let Some(t) = any.downcast_ref::<TimestampMillisecondArray>() {
        ("ms", t.timezone(), t.values().to_vec())
    } else if let Some(t) = any.downcast_ref::<TimestampMicrosecondArray>() {
        ("us", t.timezone(), t.values().to_vec())
    } else {
        let t = any.downcast_ref::<TimestampNanosecondArray>().unwrap();
        ("ns", t.timezone(), t.values().to_vec())
    };
    assert_eq!(tz, Some("UTC"));
    (unit, values)
}

// A tag name that needs quoting in CSV and escaping in a URL.
const DOOR: &str = "plant/area 1,TI-101";
const EXACT: &str = "plant/area1/FQ-200";
const DEV: f64 = 0.5;

fn reading(t: i64) -> f64 {
    10.0 * (t as f64 / 100.0).sin() + 0.3 * ((t * 7919) % 13) as f64 / 13.0
}

#[test]
fn imports_read_back_through_the_server_and_export_bit_for_bit() {
    let dir = temp_dir("server");
    let data = dir.join("data");
    let door: Vec<_> = (0..3000).map(|t| (t, reading(t))).collect();
    // The lossless tag's first block has short decimals; its second has none (0.1 * t and
    // -0.0), so it is stored as raw bits.
    let decimal: Vec<_> = (0..1000).map(|t| (t, t as f64 / 100.0)).collect();
    let raw: Vec<_> = (1000..2000)
        .map(|t| (t, if t == 1500 { -0.0 } else { t as f64 * 0.1 }))
        .collect();
    let late: Vec<_> = (200..210).map(|t| (t, t as f64 * 0.1 + 1.0)).collect();
    let files = [
        csv(&dir, "door.csv", &door),
        csv(&dir, "decimal.csv", &decimal),
        csv(&dir, "raw.csv", &raw),
        csv(&dir, "late.csv", &late),
    ];

    let server = Server::start(&data);
    let url = server.url();
    let import = |tag: &str, file: &str, codec: &[&str]| {
        let mut args = vec!["import", "--server", &url, "--tag", tag, "--batch", "700"];
        args.extend(codec);
        args.push(file);
        ok(&args)
    };
    import(
        DOOR,
        &files[0],
        &[
            "--codec",
            "swinging_door",
            "--dev",
            "0.5",
            "--max-gap",
            "100",
        ],
    );
    import(EXACT, &files[1], &["--codec", "lossless"]);
    // Read back through the server: within the bound, and exactly.
    let path = format!(
        "/interpolated?tag={}&start=0&end=2999&interval=1",
        DOOR.replace('/', "%2F")
            .replace(' ', "%20")
            .replace(',', "%2C")
    );
    let values: Vec<Value> = serde_json::from_str(&server.send("GET", &path, "")).unwrap();
    assert_eq!(values.len(), 3000);
    for (t, p) in values.iter().enumerate() {
        let v = p["v"].as_f64().unwrap();
        assert!((v - reading(t as i64)).abs() <= DEV + 1e-9, "t {t}: {v}");
    }
    let path = "/recorded?tag=plant%2Farea1%2FFQ-200&start=0&end=999";
    let recorded: Vec<Value> = serde_json::from_str(&server.send("GET", path, "")).unwrap();
    let back: Vec<_> = recorded
        .iter()
        .map(|p| (p["t"].as_i64().unwrap(), p["v"].as_f64().unwrap()))
        .collect();
    assert_eq!(back, decimal);
    server.stop(); // seals the decimal block

    let server = Server::start(&data);
    let url = server.url();
    let import = |file: &str| ok(&["import", "--server", &url, "--tag", EXACT, file]);
    import(&files[2]); // the tag exists: no --codec needed
    import(&files[3]); // late: older than the tag's current value
    server.stop(); // seals the raw-bits block and the late file

    // Unsealed points too: on-time ones with a quality, and a late one that replaces a
    // sealed late point.
    let server = Server::start(&data);
    let mut unsealed: Vec<Value> = (2000..2010)
        .map(|t| json!({"tag": EXACT, "t": t, "v": t as f64 * 0.3, "q": 0x4000_0000u32}))
        .collect();
    unsealed.push(json!({"tag": EXACT, "t": 205, "v": 0.1 + 0.2}));
    server.send("POST", "/points", &Value::from(unsealed).to_string());

    let mut exact: BTreeMap<i64, (u64, u32)> = BTreeMap::new();
    for &(t, v) in decimal.iter().chain(&raw).chain(&late) {
        exact.insert(t, (v.to_bits(), 0));
    }
    for t in 2000..2010 {
        exact.insert(t, ((t as f64 * 0.3).to_bits(), 0x4000_0000));
    }
    exact.insert(205, ((0.1 + 0.2f64).to_bits(), 0));

    // `/recorded` with a limit: pages of at most that many, each saying where the next starts,
    // together the answer without one (sealed, late and unsealed points).
    let tag = "plant%2Farea1%2FFQ-200";
    let whole: Value = serde_json::from_str(&server.send(
        "GET",
        &format!("/recorded?tag={tag}&start=0&end=3000"),
        "",
    ))
    .unwrap();
    let (mut paged, mut start, mut pages) = (Vec::new(), 0, 0);
    loop {
        let path = format!("/recorded?tag={tag}&start={start}&end=3000&limit=7");
        let page: Value = serde_json::from_str(&server.send("GET", &path, "")).unwrap();
        let points = page["points"].as_array().unwrap();
        assert!(points.len() <= 7);
        paged.extend(points.iter().cloned());
        pages += 1;
        match page["next"].as_i64() {
            Some(t) => {
                assert_eq!(points.len(), 7);
                start = t;
            }
            None => break,
        }
    }
    assert_eq!(Value::from(paged), whole);
    assert_eq!(pages, exact.len().div_ceil(7));
    for limit in ["0", "-1", "1000001", "x"] {
        let mut s = TcpStream::connect(&server.addr).unwrap();
        let path = format!("/recorded?tag={tag}&start=0&end=1&limit={limit}");
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            server.addr
        )
        .unwrap();
        let mut answer = String::new();
        s.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 400"), "{limit}: {answer}");
    }

    let url = server.url();
    for name in ["all.csv", "all.parquet"] {
        let out = dir.join(name);
        ok(&["export", "--server", &url, out.to_str().unwrap()]);
        let rows = if name.ends_with(".csv") {
            read_csv(&out)
        } else {
            read_parquet(&out)
        };
        // Every tag, in name order: the lossless one bit for bit.
        let got: BTreeMap<i64, (u64, u32)> = rows
            .iter()
            .filter(|r| r.0 == EXACT)
            .map(|r| (r.1, (r.2, r.3)))
            .collect();
        assert_eq!(got, exact, "{name}");
        assert_eq!(rows.iter().filter(|r| r.0 == EXACT).count(), exact.len());
        // The bounded one as stored, so within its bound at every reading.
        let kept: Vec<_> = rows
            .iter()
            .filter(|r| r.0 == DOOR)
            .map(|r| (r.1, f64::from_bits(r.2)))
            .collect();
        assert!(kept.len() < door.len() / 10, "{name}: {} kept", kept.len());
        // No two stored points further apart than the tag's --max-gap.
        assert!(kept.windows(2).all(|w| w[1].0 - w[0].0 <= 100), "{name}");
        for &(t, v) in &door {
            assert!(
                (interpolate(&kept, t) - v).abs() <= DEV + 1e-9,
                "{name}: t {t}"
            );
        }
        assert_eq!(rows.len(), kept.len() + exact.len());
    }
    // In small pages, many of them: the same rows, the CSV file byte for byte.
    for name in ["all.csv", "all.parquet"] {
        let paged = dir.join(format!("paged-{name}"));
        let text = ok(&[
            "export",
            "--server",
            &url,
            "--page",
            "7",
            paged.to_str().unwrap(),
        ]);
        let pages: usize = text
            .split(" points in ")
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(pages > 100, "{text}");
        if name.ends_with(".csv") {
            assert_eq!(
                std::fs::read(&paged).unwrap(),
                std::fs::read(dir.join(name)).unwrap()
            );
        } else {
            assert_eq!(read_parquet(&paged), read_parquet(&dir.join(name)));
        }
    }
    // One tag only.
    let out = dir.join("one.csv");
    ok(&[
        "export",
        "--server",
        &url,
        "--tag",
        EXACT,
        out.to_str().unwrap(),
    ]);
    assert_eq!(read_csv(&out).len(), exact.len());
    // An unknown tag is the server's error, reported.
    let (success, text) = cli(&["export", "--server", &url, "--tag", "nope", "x.csv"]);
    assert!(!success && text.contains("404"), "{text}");
    server.stop();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn offline_import_makes_a_data_directory_the_server_reads() {
    let dir = temp_dir("offline");
    let data = dir.join("data");
    let points: Vec<_> = (0..500).map(|t| (t * 10, t as f64 * 0.1)).collect();
    let file = csv(&dir, "FQ-7.csv", &points); // tag from the file name
    let d = data.to_str().unwrap();
    ok(&["import", "--dir", d, "--codec", "lossless", &file]);

    // Inspect the sealed data file and its summary.
    let archive = data.join("archive");
    let mut names: Vec<_> = std::fs::read_dir(&archive)
        .unwrap()
        .map(|e| e.unwrap().path().to_str().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(names.len(), 2, "{names:?}");
    for name in &names {
        let text = ok(&["inspect", name]);
        for want in [
            "  tag: Utf8",
            "500 points stored",
            "bytes per stored point",
            "FQ-7\t0.0\t-1\t",
        ] {
            assert!(text.contains(want), "{name}: no {want:?} in\n{text}");
        }
    }

    // While a server has the directory, nothing else opens it: not a second server, not an
    // offline import or export.
    let server = Server::start(&data);
    let exe = Path::new(env!("CARGO_BIN_EXE_vajradb-cli"))
        .with_file_name(format!("vajradb-server{}", std::env::consts::EXE_SUFFIX));
    let second = Command::new(exe)
        .args(["--dir", d, "--listen", "127.0.0.1:0"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&second.stderr);
    assert!(!second.status.success() && text.contains(d), "{text}");
    assert!(text.contains("another process"), "{text}");
    let more: Vec<_> = (500..600).map(|t| (t * 10, t as f64 * 0.1)).collect();
    let more_file = csv(&dir, "more.csv", &more);
    let offline_out = dir.join("offline.csv");
    for args in [
        vec!["import", "--dir", d, "--tag", "FQ-7", &more_file],
        vec!["export", "--dir", d, offline_out.to_str().unwrap()],
    ] {
        let (success, text) = cli(&args);
        assert!(!success && text.contains(d), "{args:?}: {text}");
        assert!(text.contains("another process"), "{args:?}: {text}");
    }
    let out = dir.join("out.csv");
    ok(&["export", "--server", &server.url(), out.to_str().unwrap()]);
    let mut want: Vec<_> = points
        .iter()
        .map(|&(t, v)| ("FQ-7".to_string(), t, v.to_bits(), 0))
        .collect();
    assert_eq!(read_csv(&out), want);
    server.stop();

    // Stopped, the directory takes more readings offline (the tag exists: no --codec), and
    // exports offline as the server exports it.
    ok(&["import", "--dir", d, "--tag", "FQ-7", &more_file]);
    let (success, text) = cli(&["import", "--dir", d, "--tag", "new", &more_file]);
    assert!(!success && text.contains("--codec"), "{text}");
    ok(&[
        "export",
        "--dir",
        d,
        "--page",
        "30",
        offline_out.to_str().unwrap(),
    ]);
    want.extend(
        more.iter()
            .map(|&(t, v)| ("FQ-7".to_string(), t, v.to_bits(), 0)),
    );
    assert_eq!(read_csv(&offline_out), want);
    let server = Server::start(&data);
    ok(&["export", "--server", &server.url(), out.to_str().unwrap()]);
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(&offline_out).unwrap()
    );
    server.stop();
    let (success, text) = cli(&["export", "--dir", "/no/such/dir", "x.csv"]);
    assert!(
        !success && text.contains("no such data directory"),
        "{text}"
    );
    let (success, text) = cli(&["export", "--dir", d, "--server", "http://x", "x.csv"]);
    assert!(!success && text.contains("not both"), "{text}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn import_converts_times_to_the_unit_of_a_directory_and_a_server() {
    let dir = temp_dir("unit");
    let data = dir.join("data");
    let d = data.to_str().unwrap();
    // Times in seconds.
    let t0 = 1_700_000_000;
    let first = csv(&dir, "TI-1.csv", &[(t0, 1.0), (t0 + 1, 2.0)]);
    // A new directory is created in the unit --unit gives.
    ok(&[
        "import", "--dir", d, "--unit", "s", "--codec", "lossless", &first,
    ]);
    assert_eq!(Catalog::open(&data).unwrap().unit(), Unit::Seconds);
    // Finer times into it: converted when whole seconds, else refused, naming the line, and
    // nothing of the file is written.
    let ms = csv(&dir, "ms.csv", &[(t0 * 1000 + 2000, 3.0)]);
    let late = csv(
        &dir,
        "late.csv",
        &[(t0 * 1000 + 3000, 9.0), (t0 * 1000 + 3500, 9.0)],
    );
    ok(&["import", "--dir", d, "--unit", "ms", "--tag", "TI-1", &ms]);
    let (success, text) = cli(&["import", "--dir", d, "--unit", "ms", "--tag", "TI-1", &late]);
    assert!(!success, "{text}");
    assert!(
        text.contains(&format!(
            "late.csv: line 3: time {} ms is not a whole number of s",
            t0 * 1000 + 3500
        )),
        "{text}"
    );

    // A server on it is in seconds: microseconds are converted, or refused.
    let server = Server::start(&data);
    let url = server.url();
    let us = csv(&dir, "us.csv", &[(t0 * 1_000_000 + 3_000_000, 4.0)]);
    let odd = csv(&dir, "odd.csv", &[(t0 * 1_000_000 + 4_000_001, 4.0)]);
    let (success, text) = cli(&[
        "import", "--server", &url, "--unit", "us", "--tag", "TI-1", &odd,
    ]);
    assert!(!success && text.contains("line 2: time"), "{text}");
    assert!(text.contains("us is not a whole number of s"), "{text}");
    ok(&[
        "import", "--server", &url, "--unit", "us", "--tag", "TI-1", &us,
    ]);
    let last = csv(&dir, "last.csv", &[(t0 + 4, 5.0)]);
    ok(&["import", "--server", &url, "--tag", "TI-1", &last]); // no --unit: as they are
    let out = dir.join("out.csv");
    ok(&["export", "--server", &url, out.to_str().unwrap()]);
    let times: Vec<i64> = read_csv(&out).iter().map(|r| r.1).collect();
    assert_eq!(times, [t0, t0 + 1, t0 + 2, t0 + 3, t0 + 4]);
    server.stop();

    // Coarser times into a finer directory: multiplied, with --max-gap; a time that does not
    // fit is refused.
    let ns = dir.join("ns");
    let n = ns.to_str().unwrap();
    ok(&[
        "import", "--dir", n, "--unit", "ns", "--codec", "lossless", &last,
    ]);
    ok(&[
        "import",
        "--dir",
        n,
        "--unit",
        "s",
        "--tag",
        "TI-2",
        "--codec",
        "swinging_door",
        "--dev",
        "1",
        "--max-gap",
        "60",
        &first,
    ]);
    let s = Catalog::open(&ns).unwrap().get("TI-2").unwrap();
    assert_eq!(
        (s.codec, s.dev, s.max_gap),
        (Codec::SwingingDoor, 1.0, 60_000_000_000)
    );
    let huge = csv(&dir, "huge.csv", &[(t0 + 10, 1.0), (10_000_000_000, 1.0)]);
    let (success, text) = cli(&["import", "--dir", n, "--unit", "s", "--tag", "TI-2", &huge]);
    assert!(!success, "{text}");
    assert!(
        text.contains("huge.csv: line 3: time 10000000000 s does not fit in ns"),
        "{text}"
    );
    let out = dir.join("ns.csv");
    ok(&["export", "--dir", n, out.to_str().unwrap()]);
    let rows: Vec<(String, i64)> = read_csv(&out).into_iter().map(|r| (r.0, r.1)).collect();
    let ns_t = |t: i64| t * 1_000_000_000;
    assert_eq!(
        rows,
        [
            ("TI-2".to_string(), ns_t(t0)),
            ("TI-2".to_string(), ns_t(t0 + 1)),
            ("last".to_string(), t0 + 4), // no --unit: as it is
        ]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn metadata_loads_into_the_servers_catalog() {
    let dir = temp_dir("metadata");
    let server = Server::start(&dir.join("data"));
    for tag in ["plant/a", "plant/b"] {
        let body = format!(r#"{{"tag":"{tag}","codec":"pla","dev":0.5,"step":0.1}}"#);
        server.send("PUT", "/tags", &body);
    }
    server.send(
        "PUT",
        "/tags",
        r#"{"tag":"plant/b","description":"kept","labels":{"x":"y"}}"#,
    );
    let file = dir.join("meta.tsv");
    std::fs::write(
        &file,
        "# tag\tdescription\tunit\nplant/a\tFlow\tm3/h\tarea=1\nplant/b\t\tdegC\nplant/zz\tGone\t\n",
    )
    .unwrap();
    let out = ok(&[
        "metadata",
        "--server",
        &server.url(),
        file.to_str().unwrap(),
    ]);
    assert!(out.contains("2 tags' metadata set"), "{out}");
    assert!(out.contains("skipped: plant/zz"), "{out}");
    let tags: Value = serde_json::from_str(&server.send("GET", "/tags", "")).unwrap();
    assert_eq!(
        tags,
        json!([
            {"tag": "plant/a", "codec": "pla", "dev": 0.5, "step": 0.1, "max_gap": 0,
             "description": "Flow", "unit": "m3/h", "labels": {"area": "1"}},
            {"tag": "plant/b", "codec": "pla", "dev": 0.5, "step": 0.1, "max_gap": 0,
             "description": "kept", "unit": "degC", "labels": {"x": "y"}},
        ])
    );
    // A bad line: nothing is sent.
    std::fs::write(&file, "plant/a\tNew\t\nplant/b\tx\ty\tnolabel\n").unwrap();
    let (success, text) = cli(&[
        "metadata",
        "--server",
        &server.url(),
        file.to_str().unwrap(),
    ]);
    assert!(!success && text.contains("line 2"), "{text}");
    let tags: Value = serde_json::from_str(&server.send("GET", "/tags", "")).unwrap();
    assert_eq!(tags[0]["description"], "Flow");
    server.stop();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn metadata_loads_into_a_stopped_directory() {
    let dir = temp_dir("metadata-dir");
    let data = dir.join("data");
    let d = data.to_str().unwrap();
    let server = Server::start(&data);
    for tag in ["plant/a", "plant/b"] {
        let body = format!(r#"{{"tag":"{tag}","codec":"pla","dev":0.5,"step":0.1}}"#);
        server.send("PUT", "/tags", &body);
    }
    server.send(
        "PUT",
        "/tags",
        r#"{"tag":"plant/b","description":"kept","labels":{"x":"y"}}"#,
    );
    let file = dir.join("meta.tsv");
    let f = file.to_str().unwrap();
    std::fs::write(
        &file,
        "# tag\tdescription\tunit\nplant/a\tFlow\tm3/h\tarea=1\nplant/b\t\tdegC\nplant/zz\tGone\t\n",
    )
    .unwrap();
    // Not while the server has the directory, and not with --server too.
    let (success, text) = cli(&["metadata", "--dir", d, f]);
    assert!(!success && text.contains("another process"), "{text}");
    let (success, text) = cli(&["metadata", "--dir", d, "--server", &server.url(), f]);
    assert!(!success && text.contains("not both"), "{text}");
    server.stop();

    let out = ok(&["metadata", "--dir", d, f]);
    assert!(out.contains("2 tags' metadata set"), "{out}");
    assert!(out.contains("skipped: plant/zz"), "{out}");
    // A bad line, or metadata the catalog refuses on any tag: nothing is written.
    std::fs::write(&file, "plant/a\tNew\t\nplant/b\tx\ty\tnolabel\n").unwrap();
    let (success, text) = cli(&["metadata", "--dir", d, f]);
    assert!(!success && text.contains("line 2"), "{text}");
    std::fs::write(&file, "plant/a\tNew\t\nplant/b\tbell\x07\t\n").unwrap();
    let (success, text) = cli(&["metadata", "--dir", d, f]);
    assert!(!success && text.contains("plant/b"), "{text}");
    // Not a data directory.
    let nowhere = dir.join("nowhere");
    let (success, text) = cli(&["metadata", "--dir", nowhere.to_str().unwrap(), f]);
    assert!(
        !success && text.contains("no such data directory"),
        "{text}"
    );
    assert!(!nowhere.exists());

    // The server reads the catalog as the server path would have left it.
    let server = Server::start(&data);
    let tags: Value = serde_json::from_str(&server.send("GET", "/tags", "")).unwrap();
    assert_eq!(
        tags,
        json!([
            {"tag": "plant/a", "codec": "pla", "dev": 0.5, "step": 0.1, "max_gap": 0,
             "description": "Flow", "unit": "m3/h", "labels": {"area": "1"}},
            {"tag": "plant/b", "codec": "pla", "dev": 0.5, "step": 0.1, "max_gap": 0,
             "description": "kept", "unit": "degC", "labels": {"x": "y"}},
        ])
    );
    server.stop();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn bench_runs_on_a_csv() {
    let dir = temp_dir("bench");
    let points: Vec<_> = (0..2000).map(|t| (t, reading(t))).collect();
    let text = ok(&["bench", &csv(&dir, "s.csv", &points)]);
    assert!(
        text.contains("2000 points") && text.contains("lossless"),
        "{text}"
    );
    // Title, header, lossless, five bounds, a blank line and the legend.
    assert_eq!(text.lines().count(), 10, "{text}");
    let (success, _) = cli(&["bench", "/no/such/file.csv"]);
    assert!(!success);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn tokens_it_makes_open_an_https_server() {
    let dir = temp_dir("https");
    let p = |f: &str| dir.join(f).to_str().unwrap().to_string();
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    std::fs::write(dir.join("cert.pem"), cert.cert.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), cert.signing_key.serialize_pem()).unwrap();

    // A token goes to its own file, owner-only; its line goes to the server's tokens file.
    let admin = ok(&[
        "token",
        "--role",
        "admin",
        "--name",
        "ops team",
        &p("admin.token"),
    ]);
    let read = ok(&["token", "--role", "read", &p("read.token")]);
    assert!(
        admin.ends_with(" admin ops team\n") && read.ends_with(" read\n"),
        "{admin}{read}"
    );
    let token = std::fs::read_to_string(dir.join("read.token")).unwrap();
    assert_eq!(token.trim().len(), 64);
    assert!(token.trim().bytes().all(|b| b.is_ascii_hexdigit()));
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(dir.join("read.token"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert!(!admin.contains(token.trim()) && !read.contains(token.trim()));
    let (made, text) = cli(&["token", "--role", "read", &p("read.token")]);
    assert!(!made, "a token file is never overwritten: {text}");
    assert!(!cli(&["token", "--role", "owner", &p("x.token")]).0);
    std::fs::write(dir.join("tokens"), admin + &read).unwrap();

    let data = dir.join("data");
    let server = Server::start_with(
        &data,
        &[
            "--tokens",
            &p("tokens"),
            "--tls-cert",
            &p("cert.pem"),
            "--tls-key",
            &p("key.pem"),
        ],
    );
    let url = format!("https://{}", server.addr);
    let points: Vec<_> = (0..100).map(|t| (t, t as f64 * 0.25)).collect();
    let file = csv(&dir, "flow.csv", &points);
    let import = |token: &str| {
        cli(&[
            "import",
            "--server",
            &url,
            "--ca",
            &p("cert.pem"),
            "--token-file",
            &p(token),
            "--codec",
            "lossless",
            &file,
        ])
    };
    let (imported, text) = import("read.token");
    assert!(!imported && text.contains("403"), "{text}");
    let (imported, text) = import("admin.token");
    assert!(imported, "{text}");

    // The token from the environment; without one, 401; without the CA, no connection.
    let out = |name: &str| dir.join(name);
    let export = Command::new(env!("CARGO_BIN_EXE_vajradb-cli"))
        .args([
            "export",
            "--server",
            &url,
            "--ca",
            &p("cert.pem"),
            &p("flow-out.csv"),
        ])
        .env("VAJRADB_TOKEN", token.trim())
        .output()
        .unwrap();
    assert!(export.status.success(), "{export:?}");
    let rows = read_csv(&out("flow-out.csv"));
    assert_eq!(rows.len(), points.len());
    for (row, (t, v)) in rows.iter().zip(&points) {
        assert_eq!((row.0.as_str(), row.1, row.2), ("flow", *t, v.to_bits()));
    }
    let (exported, text) = cli(&[
        "export",
        "--server",
        &url,
        "--ca",
        &p("cert.pem"),
        &p("b.csv"),
    ]);
    assert!(!exported && text.contains("401"), "{text}");
    let (exported, _) = cli(&[
        "export",
        "--server",
        &url,
        "--token-file",
        &p("read.token"),
        &p("c.csv"),
    ]);
    assert!(!exported);
    server.stop();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_export_imports_back_with_its_qualities_bit_for_bit() {
    let dir = temp_dir("quality");
    // Good, Uncertain, Bad and a Good subcode, by turns; values with no short decimal form;
    // sparse, then dense, so that small pages must shrink their time range.
    let codes = [0, 0x4000_0000u32, 0x8000_0000, 0x0094_0000];
    let rows: Vec<(i64, f64, u32)> = (0..400)
        .map(|i| {
            let t = if i < 200 { i * 1000 } else { 200_000 + i };
            (t, (i as f64 * 0.1).sin() * 1e3, codes[i as usize % 4])
        })
        .collect();
    let mut text = String::from("time,value,quality\n");
    for (i, (t, v, q)) in rows.iter().enumerate() {
        // The quality in decimal or hex: both read the same.
        let q = if i % 2 == 0 {
            q.to_string()
        } else {
            format!("0x{q:x}")
        };
        text += &format!("{t},{v:?},{q}\n");
    }
    let file = dir.join("flow.csv");
    std::fs::write(&file, text).unwrap();

    let server = Server::start(&dir.join("a"));
    let url = server.url();
    for tag in [DOOR, EXACT] {
        let f = file.to_str().unwrap();
        ok(&[
            "import", "--server", &url, "--tag", tag, "--codec", "lossless", f,
        ]);
    }
    server.stop(); // seals
    let server = Server::start(&dir.join("a"));
    let a = dir.join("a.csv");
    ok(&["export", "--server", &server.url(), a.to_str().unwrap()]);
    server.stop();
    let exported = read_csv(&a);
    assert_eq!(exported.len(), 2 * rows.len());
    for (tag, part) in [(DOOR, &exported[..400]), (EXACT, &exported[400..])] {
        for (got, want) in part.iter().zip(&rows) {
            assert_eq!((got.0.as_str(), got.1, got.3), (tag, want.0, want.2));
            assert_eq!(got.2, want.1.to_bits(), "t {}", want.0);
        }
    }

    // Back in, offline and through a server, and out again: the same file, byte for byte.
    let b = dir.join("b");
    let a_csv = a.to_str().unwrap();
    ok(&[
        "import",
        "--dir",
        b.to_str().unwrap(),
        "--codec",
        "lossless",
        a_csv,
    ]);
    let b_csv = dir.join("b.csv");
    ok(&[
        "export",
        "--dir",
        b.to_str().unwrap(),
        b_csv.to_str().unwrap(),
    ]);
    assert_eq!(std::fs::read(&b_csv).unwrap(), std::fs::read(&a).unwrap());
    let server = Server::start(&dir.join("c"));
    let url = server.url();
    ok(&["import", "--server", &url, "--codec", "lossless", a_csv]);
    let c_csv = dir.join("c.csv");
    let text = ok(&[
        "export",
        "--server",
        &url,
        "--page",
        "5",
        c_csv.to_str().unwrap(),
    ]);
    assert_eq!(std::fs::read(&c_csv).unwrap(), std::fs::read(&a).unwrap());
    // Every page full but each tag's last, however the density changes: 400 points a tag.
    assert!(text.contains("800 points in 160 pages"), "{text}");
    // A file that names its tags takes no --tag.
    let (success, text) = cli(&["import", "--server", &url, "--tag", "x", a_csv]);
    assert!(!success && text.contains("names its tags"), "{text}");
    server.stop();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn offline_export_in_pages_matches_a_whole_read() {
    let dir = temp_dir("pages");
    let data = dir.join("data");
    let d = data.to_str().unwrap();
    // Three seals per tag: sparse, then dense, then late points between the sparse ones.
    let sparse: Vec<_> = (0..50).map(|i| (i * 1000, reading(i * 1000))).collect();
    let dense: Vec<_> = (0..300)
        .map(|i| (60_000 + i, reading(60_000 + i)))
        .collect();
    let late: Vec<_> = (0..40).map(|i| (i * 1000 + 500, 7.0 + i as f64)).collect();
    let files = [
        csv(&dir, "sparse.csv", &sparse),
        csv(&dir, "dense.csv", &dense),
        csv(&dir, "late.csv", &late),
    ];
    for (tag, codec) in [(DOOR, "swinging_door"), (EXACT, "lossless")] {
        let dev = DEV.to_string();
        for f in &files {
            let mut args = vec!["import", "--dir", d, "--tag", tag, f];
            if f == &files[0] {
                args.extend(["--codec", codec, "--dev", &dev]);
            }
            ok(&args);
        }
    }
    assert!(
        std::fs::read_dir(data.join("archive")).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".late.")),
        "no late file"
    );
    let whole = dir.join("whole.csv");
    let text = ok(&[
        "export",
        "--dir",
        d,
        "--page",
        "1000000",
        whole.to_str().unwrap(),
    ]);
    assert!(
        text.contains("2 tags") && text.contains("in 2 pages"),
        "{text}"
    );
    let rows = read_csv(&whole);
    let exact = rows.iter().filter(|r| r.0 == EXACT).count();
    assert_eq!(exact, sparse.len() + dense.len() + late.len());
    for page in ["1", "7", "64"] {
        let paged = dir.join(format!("paged-{page}.csv"));
        let text = ok(&[
            "export",
            "--dir",
            d,
            "--page",
            page,
            paged.to_str().unwrap(),
        ]);
        // Every page full but each tag's last.
        let n: usize = page.parse().unwrap();
        let door = rows.len() - exact;
        let pages = exact.div_ceil(n) + door.div_ceil(n);
        assert!(
            text.contains(&format!("in {pages} pages")),
            "{page}: {text}"
        );
        assert_eq!(
            std::fs::read(&paged).unwrap(),
            std::fs::read(&whole).unwrap()
        );
        let parquet = dir.join(format!("paged-{page}.parquet"));
        ok(&[
            "export",
            "--dir",
            d,
            "--page",
            page,
            parquet.to_str().unwrap(),
        ]);
        assert_eq!(read_parquet(&parquet), rows, "{page}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn exports_name_their_unit_and_import_converts_from_it() {
    let dir = temp_dir("export-unit");
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let header = |file: &str| {
        let text = std::fs::read_to_string(path(file)).unwrap();
        text.lines().next().unwrap().to_string()
    };
    let unit_of = |file: &str| {
        let batch = vajradb::file::read_parquet(std::fs::read(path(file)).unwrap()).unwrap();
        times(batch.column_by_name("t").unwrap().as_ref())
    };
    let t0 = 1_700_000_000;
    let points: Vec<_> = (0..20).map(|i| (t0 + i, reading(i))).collect();
    let file = csv(&dir, "TI-1.csv", &points);

    // A directory in seconds exports `t_s`, and in Parquet, which has no timestamp type for
    // seconds, a millisecond timestamp, with the directory's unit in its metadata.
    let (s, ms, us) = (path("s"), path("ms"), path("us"));
    ok(&[
        "import", "--dir", &s, "--unit", "s", "--codec", "lossless", &file,
    ]);
    ok(&["export", "--dir", &s, &path("s.csv")]);
    ok(&["export", "--dir", &s, &path("s.parquet")]);
    assert_eq!(header("s.csv"), "tag,t_s,value,quality");
    let want: Vec<i64> = points.iter().map(|p| p.0).collect();
    let in_ms: Vec<i64> = want.iter().map(|t| t * 1000).collect();
    assert_eq!(unit_of("s.parquet"), ("ms", in_ms.clone()));
    let batch = vajradb::file::read_parquet(std::fs::read(path("s.parquet")).unwrap()).unwrap();
    let schema = batch.schema();
    let t = schema.field_with_name("t").unwrap();
    assert_eq!(t.metadata()["vajradb:time_unit"], "s");

    // Into a directory in milliseconds without --unit, both convert; out again, both name
    // milliseconds; into a new directory, it takes the files' unit.
    ok(&[
        "import", "--dir", &ms, "--unit", "ms", "--tag", "x", "--codec", "lossless", &file,
    ]);
    let (success, text) = cli(&["import", "--dir", &ms, "--unit", "ms", &path("s.csv")]);
    assert!(
        !success && text.contains("in s, not ms as --unit says"),
        "{text}"
    );
    ok(&[
        "import",
        "--dir",
        &ms,
        "--codec",
        "lossless",
        &path("s.csv"),
    ]);
    ok(&["export", "--dir", &ms, "--tag", "TI-1", &path("ms.csv")]);
    ok(&["export", "--dir", &ms, "--tag", "TI-1", &path("ms.parquet")]);
    assert_eq!(header("ms.csv"), "tag,t_ms,value,quality");
    assert_eq!(unit_of("ms.parquet"), ("ms", in_ms.clone()));
    let rows = read_csv(&dir.join("ms.csv"));
    assert_eq!(rows.iter().map(|r| r.1).collect::<Vec<_>>(), in_ms);
    assert_eq!(read_parquet(&dir.join("ms.parquet")), rows);
    ok(&[
        "import",
        "--dir",
        &us,
        "--codec",
        "lossless",
        &path("ms.parquet"),
    ]);
    assert_eq!(
        Catalog::open(&dir.join("us")).unwrap().unit(),
        Unit::Milliseconds
    );
    ok(&[
        "import",
        "--dir",
        &path("s2"),
        "--codec",
        "lossless",
        &path("s.parquet"),
    ]);
    ok(&["export", "--dir", &path("s2"), &path("s2.csv")]);
    assert_eq!(
        std::fs::read(path("s2.csv")).unwrap(),
        std::fs::read(path("s.csv")).unwrap()
    );

    // Milliseconds that are not whole seconds are refused going back, naming the row.
    ok(&[
        "import",
        "--dir",
        &ms,
        "--tag",
        "odd",
        "--codec",
        "lossless",
        &csv(&dir, "odd.csv", &[(t0 * 1000 + 1, 1.0)]),
    ]);
    ok(&["export", "--dir", &ms, "--tag", "odd", &path("odd.parquet")]);
    let (success, text) = cli(&[
        "import",
        "--dir",
        &s,
        "--codec",
        "lossless",
        &path("odd.parquet"),
    ]);
    assert!(!success, "{text}");
    assert!(
        text.contains("odd.parquet: row 1: time 1700000000001 ms is not a whole number of s"),
        "{text}"
    );

    // Files from before the unit was named: as they are, or from --unit.
    let old_csv = path("old.csv");
    std::fs::write(
        &old_csv,
        format!("tag,t,value,quality\nold,{},1.5,0\n", t0 * 1000),
    )
    .unwrap();
    let batch = RecordBatch::try_from_iter([
        (
            "tag",
            std::sync::Arc::new(StringArray::from(vec!["old-pq"])) as _,
        ),
        ("t", std::sync::Arc::new(Int64Array::from(vec![t0])) as _),
        (
            "value",
            std::sync::Arc::new(Float64Array::from(vec![2.5])) as _,
        ),
        (
            "quality",
            std::sync::Arc::new(UInt32Array::from(vec![0u32])) as _,
        ),
    ])
    .unwrap();
    std::fs::write(
        path("old.parquet"),
        vajradb::file::write_parquet(&batch).unwrap(),
    )
    .unwrap();
    ok(&[
        "import",
        "--dir",
        &s,
        "--codec",
        "lossless",
        &path("old.parquet"),
    ]);
    ok(&[
        "import", "--dir", &s, "--unit", "ms", "--codec", "lossless", &old_csv,
    ]);
    ok(&["export", "--dir", &s, "--tag", "old", &path("old-out.csv")]);
    ok(&[
        "export",
        "--dir",
        &s,
        "--tag",
        "old-pq",
        &path("old-pq.csv"),
    ]);
    assert_eq!(
        read_csv(&dir.join("old-out.csv")),
        [("old".into(), t0, 1.5f64.to_bits(), 0)]
    );
    assert_eq!(
        read_csv(&dir.join("old-pq.csv")),
        [("old-pq".into(), t0, 2.5f64.to_bits(), 0)]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn import_reads_files_in_batches_and_writes_nothing_if_a_late_line_is_bad() {
    let dir = temp_dir("batches");
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let (d, d2) = (path("data"), path("data2"));
    let points: Vec<_> = (0..100).map(|t| (t, reading(t))).collect();
    let file = csv(&dir, "TI-1.csv", &points);
    let want: Vec<_> = (points.iter())
        .map(|&(t, v)| ("TI-1".to_string(), t, v.to_bits(), 0))
        .collect();

    // A CSV series in batches of 7, 15 of them: every reading is there.
    ok(&[
        "import", "--dir", &d, "--codec", "lossless", "--batch", "7", &file,
    ]);
    ok(&["export", "--dir", &d, &path("all.csv")]);
    ok(&["export", "--dir", &d, &path("all.parquet")]);
    assert_eq!(read_csv(&dir.join("all.csv")), want);
    // Exported files too, CSV and Parquet.
    for export in ["all.csv", "all.parquet"] {
        let _ = std::fs::remove_dir_all(&d2);
        ok(&[
            "import",
            "--dir",
            &d2,
            "--codec",
            "lossless",
            "--batch",
            "7",
            &path(export),
        ]);
        ok(&["export", "--dir", &d2, &path("back.csv")]);
        assert_eq!(read_csv(&dir.join("back.csv")), want, "{export}");
    }

    // A bad line, or a time that cannot be converted, in the last batch: refused, naming it,
    // and nothing of the file is written, though earlier batches were read.
    let more: Vec<_> = (100..200).map(|t| (t, reading(t))).collect();
    let bad_line = csv(&dir, "bad-line.csv", &more);
    let mut text = std::fs::read_to_string(&bad_line).unwrap();
    text += "x,1\n";
    std::fs::write(&bad_line, text).unwrap();
    let in_us: Vec<_> = more.iter().map(|&(t, v)| (t * 1000, v)).collect();
    let mut bad_time = in_us.clone();
    bad_time.push((200_000 + 1, 1.0)); // not a whole millisecond
    let bad_time = csv(&dir, "bad-time.csv", &bad_time);
    let bad = [
        (&bad_line, "ms", "bad-line.csv: line 102: expected"),
        (&bad_time, "us", "bad-time.csv: line 102: time 200001 us"),
    ];
    for (file, unit, why) in bad {
        let (success, text) = cli(&[
            "import", "--dir", &d, "--tag", "TI-1", "--unit", unit, "--batch", "7", file,
        ]);
        assert!(!success && text.contains(why), "{text}");
    }
    ok(&["export", "--dir", &d, &path("after.csv")]);
    assert_eq!(read_csv(&dir.join("after.csv")), want);

    // Through a server, the same: in batches, and nothing sent for a bad file.
    let server = Server::start(Path::new(&d));
    let url = server.url();
    for (file, unit, why) in bad {
        let (success, text) = cli(&[
            "import", "--server", &url, "--tag", "TI-1", "--unit", unit, "--batch", "7", file,
        ]);
        assert!(!success && text.contains(why), "{text}");
    }
    let (success, text) = cli(&[
        "import", "--server", &url, "--tag", "TI-2", "--codec", "lossless", &bad_line,
    ]);
    assert!(!success && text.contains("line 102"), "{text}");
    assert!(!server.send("GET", "/tags", "").contains("TI-2")); // not even defined
    let recorded = |tag: &str| {
        let answer = server.send(
            "GET",
            &format!("/recorded?tag={tag}&start=0&end=200000"),
            "",
        );
        serde_json::from_str::<Vec<Value>>(&answer).unwrap().len()
    };
    assert_eq!(recorded("TI-1"), 100);
    let good = csv(&dir, "good.csv", &in_us);
    ok(&[
        "import", "--server", &url, "--tag", "TI-1", "--unit", "us", "--batch", "7", &good,
    ]);
    assert_eq!(recorded("TI-1"), 200);
    server.stop();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn import_reads_parquet_written_by_other_tools() {
    use arrow_array::types::{Int32Type, UInt16Type};
    use arrow_array::{DictionaryArray, LargeStringArray, StringViewArray};
    use std::sync::Arc;
    let dir = temp_dir("other-parquet");
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let d = path("data");
    let t0 = 1_700_000_000; // seconds
    let s = [t0, t0 + 1];
    let scaled = |k: i64| s.iter().map(|t| t * k).collect::<Vec<_>>();
    fn two(tag: &str) -> [&str; 2] {
        [tag, tag]
    }
    // `tag` as each text type, `t` as a timestamp in each unit, with or without a time zone.
    type Columns = (&'static str, Arc<dyn Array>, Arc<dyn Array>);
    let files: Vec<Columns> = vec![
        (
            "utf8",
            Arc::new(StringArray::from_iter_values(two("utf8"))),
            Arc::new(TimestampSecondArray::from(s.to_vec())),
        ),
        (
            "large",
            Arc::new(LargeStringArray::from_iter_values(two("large"))),
            Arc::new(TimestampMillisecondArray::from(scaled(1000)).with_timezone("UTC")),
        ),
        (
            "view",
            Arc::new(StringViewArray::from_iter_values(two("view"))),
            Arc::new(TimestampMicrosecondArray::from(scaled(1_000_000))),
        ),
        (
            "dict",
            Arc::new(
                two("dict")
                    .into_iter()
                    .collect::<DictionaryArray<Int32Type>>(),
            ),
            Arc::new(TimestampNanosecondArray::from(scaled(1_000_000_000)).with_timezone("+01:00")),
        ),
        (
            "dict-large",
            Arc::new(DictionaryArray::<UInt16Type>::new(
                vec![0u16, 0].into(),
                Arc::new(LargeStringArray::from_iter_values(["dict-large"])),
            )),
            Arc::new(TimestampMillisecondArray::from(scaled(1000))),
        ),
    ];
    let write = |name: &str, tag: Arc<dyn Array>, t: Arc<dyn Array>| {
        let batch = RecordBatch::try_from_iter([
            ("tag", tag),
            ("t", t),
            ("value", Arc::new(Float64Array::from(vec![1.5, 2.5])) as _),
            (
                "quality",
                Arc::new(UInt32Array::from(vec![0u32, 1 << 31])) as _,
            ),
        ])
        .unwrap();
        let file = path(&format!("{name}.parquet"));
        std::fs::write(&file, vajradb::file::write_parquet(&batch).unwrap()).unwrap();
        file
    };
    // `t` as a plain integer: in --unit, else as it is.
    let int = |name: &str, t: Vec<i64>| {
        let tag = Arc::new(StringArray::from_iter_values(two(name)));
        write(name, tag, Arc::new(Int64Array::from(t)))
    };
    // (First, so that the new directory is in milliseconds: it takes the first file's unit.)
    ok(&[
        "import",
        "--dir",
        &d,
        "--codec",
        "lossless",
        &int("int-ms", scaled(1000)),
    ]);
    ok(&[
        "import",
        "--dir",
        &d,
        "--unit",
        "s",
        "--codec",
        "lossless",
        &int("int-s", s.to_vec()),
    ]);
    let mut tags = vec!["int-ms", "int-s"];
    for (name, tag, t) in files {
        let file = write(name, tag, t);
        ok(&["import", "--dir", &d, "--codec", "lossless", &file]);
        tags.push(name);
    }
    tags.sort();
    // All in the directory's milliseconds, converted exactly.
    ok(&["export", "--dir", &d, &path("out.csv")]);
    let mut want = Vec::new();
    for tag in tags {
        want.push((tag.to_string(), t0 * 1000, 1.5f64.to_bits(), 0));
        want.push((tag.to_string(), (t0 + 1) * 1000, 2.5f64.to_bits(), 1 << 31));
    }
    let mut got = read_csv(&dir.join("out.csv"));
    got.sort();
    assert_eq!(got, want);
    // A `tag` of another type is refused.
    let file = write(
        "numbers",
        Arc::new(Int64Array::from(vec![1, 1])),
        Arc::new(TimestampSecondArray::from(s.to_vec())),
    );
    let (success, text) = cli(&["import", "--dir", &d, "--codec", "lossless", &file]);
    assert!(
        !success && text.contains("numbers.parquet: expected the columns"),
        "{text}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Every query the server answers for `tag` over a few ranges: recorded, interpolated and
/// plot as JSON text, so they compare bit for bit, and each time-weighted answer as numbers.
fn every_query(server: &Server, tag: &str) -> (String, Vec<(f64, i64)>) {
    let (mut text, mut weighted) = (String::new(), Vec::new());
    for (start, end) in [
        (0, 2999),
        (-100, 5000),
        (10, 990),
        (1003, 1500),
        (2500, 2600),
    ] {
        let range = format!("tag={tag}&start={start}&end={end}");
        for query in [
            "recorded?",
            "interpolated?interval=7&",
            "plot?intervals=13&",
        ] {
            text += &server.send("GET", &format!("/{query}{range}"), "");
        }
        let w: Value =
            serde_json::from_str(&server.send("GET", &format!("/time-weighted?{range}"), ""))
                .unwrap();
        weighted.push((
            w["integral"].as_f64().unwrap(),
            w["duration"].as_i64().unwrap(),
        ));
    }
    (text, weighted)
}

/// Time-weighted answers the same, up to the last bits of an integral summed in another order
/// (from summaries once the late points are folded in).
fn same_weighted(a: &[(f64, i64)], b: &[(f64, i64)]) {
    assert_eq!(a.len(), b.len());
    for (x, y) in a.iter().zip(b) {
        assert_eq!(x.1, y.1);
        assert!(
            (x.0 - y.0).abs() <= 1e-12 * y.0.abs().max(1.0),
            "{x:?} vs {y:?}"
        );
    }
}

#[test]
fn compact_folds_an_offline_import_s_late_files_in() {
    let dir = temp_dir("compact");
    let data = dir.join("data");
    let d = data.to_str().unwrap();
    // On time, every seventh reading left out; then those, late, in four imports (four late
    // files), the first block's wrong at first and right in a later import.
    let on_time: Vec<_> = (0..3000)
        .filter(|t| t % 7 != 3)
        .map(|t| (t, reading(t)))
        .collect();
    let file = csv(&dir, "TI-1.csv", &on_time);
    ok(&[
        "import",
        "--dir",
        d,
        "--codec",
        "swinging_door",
        "--dev",
        "0.5",
        &file,
    ]);
    let late = |from: i64, to: i64, off: f64| -> Vec<(i64, f64)> {
        (from..to)
            .filter(|t| t % 7 == 3)
            .map(|t| (t, reading(t) + off))
            .collect()
    };
    for (k, points) in [
        late(0, 1000, 100.0),
        late(1000, 2000, 0.0),
        late(0, 1000, 0.0),
        late(2000, 3000, 0.0),
    ]
    .iter()
    .enumerate()
    {
        let file = csv(&dir, &format!("late{k}.csv"), points);
        ok(&["import", "--dir", d, "--tag", "TI-1", &file]);
    }
    let late_files = || {
        std::fs::read_dir(data.join("archive"))
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".late.")
            })
            .count()
    };
    assert_eq!(late_files(), 8, "four late files and their summaries");

    let server = Server::start(&data);
    let before = every_query(&server, "TI-1");
    // While the server holds the directory, compact refuses it.
    let (success, text) = cli(&["compact", "--dir", d]);
    assert!(!success && text.contains("another process"), "{text}");
    server.stop();

    let text = ok(&["compact", "--dir", d]);
    assert!(text.contains("folded 4 late files"), "{text}");
    assert_eq!(late_files(), 0);
    assert!(!data.join("archive/compaction").exists());
    let server = Server::start(&data);
    let after = every_query(&server, "TI-1");
    assert_eq!(after.0, before.0);
    same_weighted(&after.1, &before.1);
    // The late readings read back exactly, the first import's wrong values replaced.
    let at: Value =
        serde_json::from_str(&server.send("GET", "/recorded?tag=TI-1&start=3&end=3", "")).unwrap();
    assert_eq!(at[0]["v"].as_f64(), Some(reading(3)));
    server.stop();

    let text = ok(&["compact", "--dir", d]);
    assert!(text.contains("folded 0 late files"), "{text}");
    let (success, text) = cli(&["compact", "--dir", dir.join("none").to_str().unwrap()]);
    assert!(
        !success && text.contains("no such data directory"),
        "{text}"
    );
    assert!(!dir.join("none").exists());
    let (success, text) = cli(&["compact"]);
    assert!(!success && text.contains("needs --dir"), "{text}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Copies data directory `from` to `to`, which must not exist, leaving out the lock.
fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()));
        } else if e.file_name() != "lock" {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

/// What a data directory holds: every file but the lock and the catalog, by path, with its
/// bytes, and the catalog's tags with their ids, settings and metadata. The catalog's file is
/// compared through `Catalog`, since redb rewrites its header whenever it is opened for writing.
type Contents = (BTreeMap<PathBuf, Vec<u8>>, Vec<String>);

fn contents(dir: &Path) -> Contents {
    let catalog = Catalog::open(dir).unwrap();
    let tags = (catalog.tags_under(""))
        .map(|(t, s, m)| format!("{t} {:?} {s:?} {m:?}", catalog.id(&t)))
        .collect();
    (files(dir), tags)
}

fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut all = BTreeMap::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            all.extend(files(&e.path()));
        } else if e.file_name() != "lock" && e.file_name() != "catalog.redb" {
            all.insert(e.path(), std::fs::read(e.path()).unwrap());
        }
    }
    all
}

/// A data directory with `TI-1` (swinging door) and `TI-2` (lossless) imported offline, each
/// with a late file; `TI-3`, too, with `with_third`. Then a server writes on-time points for
/// each and is killed, so the log holds them unsealed.
fn deletable(dir: &Path, with_third: bool) -> PathBuf {
    let data = dir.join("data");
    let d = data.to_str().unwrap();
    let on_time: Vec<_> = (0..3000)
        .filter(|t| t % 7 != 3)
        .map(|t| (t, reading(t)))
        .collect();
    let late: Vec<_> = (0..3000)
        .filter(|t| t % 7 == 3)
        .map(|t| (t, reading(t)))
        .collect();
    let tags: &[(&str, &[&str])] = &[
        ("TI-1", &["--codec", "swinging_door", "--dev", "0.5"]),
        ("TI-2", &["--codec", "lossless"]),
        ("TI-3", &["--codec", "deadband", "--dev", "0.5"]),
    ];
    for (tag, codec) in &tags[..2 + with_third as usize] {
        let file = csv(dir, &format!("{tag}.csv"), &on_time);
        let mut args = vec!["import", "--dir", d, "--tag", tag];
        args.extend(*codec);
        args.push(&file);
        ok(&args);
        let file = csv(dir, &format!("{tag}-late.csv"), &late);
        ok(&["import", "--dir", d, "--tag", tag, &file]);
    }
    let server = Server::start(&data);
    let points: Vec<Value> = (3000..3010)
        .flat_map(|t| ["TI-1", "TI-2"].map(|tag| json!({"tag": tag, "t": t, "v": reading(t)})))
        .collect();
    server.send("POST", "/points", &Value::from(points).to_string());
    drop(server); // SIGKILL: the points stay in the log
    data
}

/// What a server on `data` answers: its tags, every query of `tags`, then of `TI-1` defined
/// again as lossless with two new readings, before all of its old ones.
/// [`every_query`]'s answers.
type Answers = (String, Vec<(f64, i64)>);

fn after_delete(data: &Path, tags: &[&str]) -> (String, Vec<Answers>) {
    let server = Server::start(data);
    let listed = server.send("GET", "/tags", "");
    let mut answers: Vec<_> = tags.iter().map(|t| every_query(&server, t)).collect();
    server.send("PUT", "/tags", r#"{"tag": "TI-1", "codec": "lossless"}"#);
    server.send(
        "POST",
        "/points",
        r#"[{"tag": "TI-1", "t": 5, "v": 1.5}, {"tag": "TI-1", "t": 6, "v": 2.5}]"#,
    );
    let recorded = server.send("GET", "/recorded?tag=TI-1&start=-100&end=5000", "");
    let at: Value = serde_json::from_str(&recorded).unwrap();
    assert_eq!(
        at.as_array().unwrap().len(),
        2,
        "only the new readings: {at}"
    );
    answers.push((recorded, Vec::new()));
    server.stop();
    (listed, answers)
}

#[test]
fn delete_offline_answers_as_a_delete_through_the_server() {
    let dir = temp_dir("delete");
    let data = deletable(&dir, false);
    let (api, offline) = (dir.join("api"), dir.join("offline"));
    copy_dir(&data, &api);
    copy_dir(&data, &offline);

    let server = Server::start(&api);
    server.send("DELETE", "/tags?tag=TI-1", "");
    server.stop();
    let d = offline.to_str().unwrap();
    // An unknown tag is an error, changing nothing.
    let before = contents(&offline);
    let (success, text) = cli(&["delete", "--dir", d, "--tag", "TI-9"]);
    assert!(!success && text.contains("TI-9: no such tag"), "{text}");
    assert_eq!(contents(&offline), before);
    let (success, text) = cli(&["delete", "--dir", d]);
    assert!(!success && text.contains("needs --tag"), "{text}");
    let text = ok(&["delete", "--dir", d, "--tag", "TI-1"]);
    assert!(text.contains("deleted TI-1"), "{text}");
    assert!(offline.join("archive/deleted").exists());

    let want = after_delete(&api, &["TI-2"]);
    assert!(
        !want.0.contains("TI-1") && want.0.contains("TI-2"),
        "{}",
        want.0
    );
    assert_eq!(after_delete(&offline, &["TI-2"]), want);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn purge_removes_deleted_history_through_a_kill() {
    let dir = temp_dir("purge");
    let data = deletable(&dir, true);
    let d = data.to_str().unwrap();
    ok(&["delete", "--dir", d, "--tag", "TI-1"]);
    let server = Server::start(&data);
    let before: Vec<_> = ["TI-2", "TI-3"].map(|t| every_query(&server, t)).into();
    server.stop();
    let fixture = dir.join("fixture");
    copy_dir(&data, &fixture);
    // Killed at times from its start to past its end: every other tag answers the same.
    let exe = env!("CARGO_BIN_EXE_vajradb-cli");
    let mut killed = 0;
    for ms in (0..200).step_by(10) {
        let copy = dir.join(format!("kill{ms}"));
        copy_dir(&fixture, &copy);
        let mut child = Command::new(exe)
            .args(["purge", "--dir", copy.to_str().unwrap()])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(ms));
        killed += child.try_wait().unwrap().is_none() as usize;
        child.kill().unwrap(); // SIGKILL
        child.wait().unwrap();
        let server = Server::start(&copy);
        for (tag, want) in ["TI-2", "TI-3"].iter().zip(&before) {
            let got = every_query(&server, tag);
            assert_eq!(got.0, want.0, "{tag}, killed after {ms} ms");
            same_weighted(&got.1, &want.1);
        }
        assert!(!server.send("GET", "/tags", "").contains("TI-1"));
        server.stop();
        assert!(!copy.join("archive/compaction").exists());
        std::fs::remove_dir_all(&copy).unwrap();
    }
    assert!(killed > 0, "never killed while running");

    let text = ok(&["purge", "--dir", d]);
    assert!(text.contains("purged 1 deletion (TI-1): "), "{text}");
    assert!(!data.join("archive/deleted").exists());
    // No file holds the deleted tag's blocks any more, hidden or not.
    for e in std::fs::read_dir(data.join("archive")).unwrap() {
        let path = e.unwrap().path();
        let name = path.to_str().unwrap();
        assert!(!name.contains(".late."), "{name}: late files are folded in");
        if name.contains(".summary.") {
            let text = ok(&["inspect", name]);
            assert!(!text.contains("TI-1"), "{text}");
        }
    }
    let text = ok(&["purge", "--dir", d]);
    assert!(text.contains("nothing to purge"), "{text}");
    // Defined again, the name starts empty; the other tags answer as before.
    let (_, answers) = after_delete(&data, &["TI-2", "TI-3"]);
    for ((got, want), tag) in answers.iter().zip(&before).zip(["TI-2", "TI-3"]) {
        assert_eq!(got.0, want.0, "{tag}");
        same_weighted(&got.1, &want.1);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn purge_leaves_a_directory_from_0_4_as_it_is() {
    let dir = temp_dir("purge-0.4");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../vajradb/tests/fixtures/data-0.4");
    let data = dir.join("data");
    copy_dir(&fixture, &data);
    let before = contents(&data);
    let text = ok(&["purge", "--dir", data.to_str().unwrap()]);
    assert!(text.contains("nothing to purge"), "{text}");
    assert_eq!(contents(&data), before);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A file with a time more than `--max-ahead` ahead of the clock is refused, writing nothing,
/// offline and through a server, which refuses it too; `--max-ahead 0` imports it.
#[test]
fn import_refuses_times_ahead_of_the_clock() {
    let dir = temp_dir("ahead");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let day = 86_400_000;
    let file = csv(&dir, "FC-1.csv", &[(now, 1.0), (now + day, 2.0)]);
    let data = dir.join("data");
    let d = data.to_str().unwrap();
    let import = |to: &[&str], more: &[&str]| {
        let mut args = vec!["import"];
        args.extend(to);
        args.extend(["--codec", "lossless"]);
        args.extend(more);
        args.push(&file);
        cli(&args)
    };
    let (success, text) = import(&["--dir", d], &[]);
    assert!(
        !success && text.contains("line 3") && text.contains("--max-ahead"),
        "{text}"
    );
    assert!(import(&["--dir", d], &["--max-ahead", "0"]).0);
    let csv_out = dir.join("out.csv");
    ok(&["export", "--dir", d, csv_out.to_str().unwrap()]);
    assert_eq!(read_csv(&csv_out).len(), 2);

    let server = Server::start(&dir.join("checked"));
    let url = server.url();
    let (success, text) = import(&["--server", &url], &[]);
    assert!(!success && text.contains("line 3"), "{text}");
    let (success, text) = import(&["--server", &url], &["--max-ahead", "0"]);
    assert!(
        !success && text.contains("400") && text.contains("ahead"),
        "{text}"
    );
    ok(&["export", "--server", &url, csv_out.to_str().unwrap()]);
    assert_eq!(read_csv(&csv_out).len(), 0, "nothing written");
    server.stop();
    let server = Server::start_with(&dir.join("unchecked"), &["--max-ahead", "0"]);
    let (success, text) = import(&["--server", &server.url()], &["--max-ahead", "0"]);
    assert!(success, "{text}");
    server.stop();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `suggest` reads a noisy series from a CSV file and from a server's lossless tag, and
/// proposes the same bound for both, from the noise: the synthetic signal's, uniform 0.2 wide
/// (σ about 0.058), gives 3σ rounded up, 0.2, with `bench`'s row at it; its lines load back
/// through `PUT /tags`. A lossy tag is refused.
#[test]
fn suggest_proposes_a_bound_from_the_noise() {
    let dir = temp_dir("suggest");
    let points = vajradb::codec::synthetic(5000, 0.2);
    let file = csv(&dir, "TI-9.csv", &points);
    let text = ok(&["suggest", &file]);
    assert!(text.contains("TI-9: 5000 readings"), "{text}");
    assert!(text.contains("swinging_door dev 0.2 step 0.01"), "{text}");
    assert!(text.contains("    0.2000      0.01  "), "{text}");

    let server = Server::start(&dir.join("data"));
    let url = server.url();
    ok(&["import", "--server", &url, "--codec", "lossless", &file]);
    server.send(
        "PUT",
        "/tags",
        r#"{"tag": "lossy", "codec": "swinging_door", "dev": 1}"#,
    );
    let out = dir.join("suggested.jsonl");
    let text = ok(&["suggest", "--server", &url, "--out", out.to_str().unwrap()]);
    assert!(
        text.contains("TI-9: 5000 readings") && !text.contains("lossy:"),
        "{text}"
    );
    let lines = std::fs::read_to_string(&out).unwrap();
    let line: Value = serde_json::from_str(lines.trim()).unwrap();
    assert_eq!(
        line,
        json!({"tag": "TI-9", "codec": "swinging_door", "dev": 0.2, "step": 0.01})
    );
    let (success, text) = cli(&["suggest", "--server", &url, "--tag", "lossy"]);
    assert!(!success && text.contains("lossless"), "{text}");
    server.stop();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `settings` loads the lines `suggest --out` writes into a server, or a stopped directory,
/// keeping each tag's `max_gap` unless a line sets it and defining tags not in the catalog;
/// a bad line anywhere and nothing is set.
#[test]
fn settings_load_into_a_server_and_a_stopped_directory() {
    let dir = temp_dir("settings");
    let data = dir.join("data");
    let d = data.to_str().unwrap();
    let server = Server::start(&data);
    let url = server.url();
    server.send(
        "PUT",
        "/tags",
        r#"{"tag": "TI-9", "codec": "lossless", "max_gap": 5000}"#,
    );
    let file = dir.join("suggested.jsonl");
    let f = file.to_str().unwrap();
    let tags = |server: &Server| -> Value {
        serde_json::from_str(&server.send("GET", "/tags", "")).unwrap()
    };

    // A bad line, a repeated tag or a field that is not a setting: nothing is sent.
    let good = r#"{"tag": "TI-9", "codec": "swinging_door", "dev": 0.2, "step": 0.01}"#;
    for (bad, why) in [
        (
            r#"{"tag": "PI-1", "codec": "pla", "dev": -1, "step": 0}"#,
            "dev",
        ),
        (
            r#"{"tag": "PI-1", "codec": "nope", "dev": 1, "step": 0}"#,
            "no codec",
        ),
        (good, "repeated tag"),
        (
            r#"{"tag": "PI-1", "codec": "pla", "dev": 1, "step": 0, "unit": "x"}"#,
            "unit",
        ),
        ("not json", "line 3"),
    ] {
        std::fs::write(&file, format!("{good}\n\n{bad}\n")).unwrap();
        let (success, text) = cli(&["settings", "--server", &url, f]);
        assert!(
            !success && text.contains("line 3") && text.contains(why),
            "{text}"
        );
    }
    assert_eq!(tags(&server)[0]["codec"], "lossless");

    let new = r#"{"tag": "PI-1", "codec": "pla", "dev": 1, "step": 0.1, "max_gap": 7}"#;
    std::fs::write(&file, format!("{good}\n{new}\n")).unwrap();
    let out = ok(&["settings", "--server", &url, f]);
    assert!(out.contains("2 tags' settings set, 1 of them new"), "{out}");
    assert_eq!(
        tags(&server),
        json!([
            {"tag": "PI-1", "codec": "pla", "dev": 1.0, "step": 0.1, "max_gap": 7},
            {"tag": "TI-9", "codec": "swinging_door", "dev": 0.2, "step": 0.01, "max_gap": 5000},
        ])
    );

    // Offline: not while the server has the directory, nor with --server too.
    let changed = r#"{"tag": "TI-9", "codec": "deadband", "dev": 0.5, "step": 0}
{"tag": "PI-1", "codec": "pla", "dev": 2, "step": 0.1, "max_gap": 9}
{"tag": "FI-2", "codec": "lossless", "dev": 0, "step": 0}
"#;
    std::fs::write(&file, changed).unwrap();
    let (success, text) = cli(&["settings", "--dir", d, f]);
    assert!(!success && text.contains("another process"), "{text}");
    let (success, text) = cli(&["settings", "--dir", d, "--server", &url, f]);
    assert!(!success && text.contains("not both"), "{text}");
    server.stop();
    let out = ok(&["settings", "--dir", d, f]);
    assert!(out.contains("3 tags' settings set, 1 of them new"), "{out}");
    let nowhere = dir.join("nowhere");
    let (success, text) = cli(&["settings", "--dir", nowhere.to_str().unwrap(), f]);
    assert!(
        !success && text.contains("no such data directory"),
        "{text}"
    );
    let server = Server::start(&data);
    assert_eq!(
        tags(&server),
        json!([
            {"tag": "FI-2", "codec": "lossless", "dev": 0.0, "step": 0.0, "max_gap": 0},
            {"tag": "PI-1", "codec": "pla", "dev": 2.0, "step": 0.1, "max_gap": 9},
            {"tag": "TI-9", "codec": "deadband", "dev": 0.5, "step": 0.0, "max_gap": 5000},
        ])
    );
    server.stop();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn wide_export_matches_the_servers_wide_table() {
    let dir = temp_dir("wide");
    // Good, Uncertain and Bad by turns, every 10 ms, for the lossless tag; every 25 ms for the
    // compressed one, from 100 ms on.
    let codes = [0, 0x4000_0000u32, 0x8000_0000];
    let mut text = String::from("time,value,quality\n");
    for i in 0..100i64 {
        text += &format!(
            "{},{:?},{}\n",
            i * 10,
            reading(i * 10),
            codes[i as usize % 3]
        );
    }
    let exact = dir.join("exact.csv");
    std::fs::write(&exact, text).unwrap();
    let door: Vec<_> = (4..40).map(|i| (i * 25, reading(i * 25))).collect();
    let door = csv(&dir, "door.csv", &door);
    let data = dir.join("data");
    let server = Server::start(&data);
    let url = server.url();
    let dev = DEV.to_string();
    let e = exact.to_str().unwrap();
    ok(&[
        "import", "--server", &url, "--tag", EXACT, "--codec", "lossless", e,
    ]);
    ok(&[
        "import",
        "--server",
        &url,
        "--tag",
        DOOR,
        "--codec",
        "swinging_door",
        "--dev",
        &dev,
        &door,
    ]);

    // Sealed, so that the newest stretch is final and the stopped directory reads the same.
    server.stop();
    let server = Server::start(&data);
    let url = server.url();
    // The server's table, from before the tags' first points to after their last.
    let tags = format!("tag={}&tag={}", enc(DOOR), enc(EXACT));
    let range = "start=-20&end=1010&interval=7";
    let want = server.send("GET", &format!("/wide?{tags}&{range}&format=csv"), "");
    let want = want.replacen("t,", "t_ms,", 1);
    let wide = [
        "--wide", "7", "--start", "-20", "--end", "1010", "--tag", DOOR, "--tag", EXACT,
    ];
    for page in ["2", "5", "1000"] {
        let out = dir.join(format!("wide-{page}.csv"));
        let text = ok(&[
            &["export", "--server", &url, "--page", page][..],
            &wide,
            &[out.to_str().unwrap()],
        ]
        .concat());
        assert!(text.contains("2 tags, 148 rows"), "{text}");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), want, "page {page}");
    }
    let parquet = dir.join("wide.parquet");
    ok(&[
        &["export", "--server", &url][..],
        &wide,
        &[parquet.to_str().unwrap()],
    ]
    .concat());
    server.stop();

    // Offline, the same file.
    let out = dir.join("offline.csv");
    let d = data.to_str().unwrap();
    ok(&[
        &["export", "--dir", d, "--page", "3"][..],
        &wide,
        &[out.to_str().unwrap()],
    ]
    .concat());
    assert_eq!(std::fs::read_to_string(&out).unwrap(), want);

    // Parquet: the same values, null where the CSV is empty.
    let batch = vajradb::file::read_parquet(std::fs::read(&parquet).unwrap()).unwrap();
    let (unit, t) = times(batch.column_by_name("t").unwrap().as_ref());
    assert_eq!(unit, "ms");
    let mut lines = want.lines().skip(1);
    for (i, t) in t.iter().enumerate() {
        let mut line = t.to_string();
        for tag in [DOOR, EXACT] {
            let col = |name: &str| batch.column_by_name(name).unwrap().clone();
            let v = col(tag);
            let v = v.as_any().downcast_ref::<Float64Array>().unwrap();
            let q = col(&format!("{tag}.q"));
            let q = q.as_any().downcast_ref::<UInt32Array>().unwrap();
            let v = v.is_valid(i).then(|| format!("{:?}", v.value(i)));
            let q = q.is_valid(i).then(|| q.value(i).to_string());
            line += &format!(",{},{}", v.unwrap_or_default(), q.unwrap_or_default());
        }
        assert_eq!(lines.next(), Some(line.as_str()));
    }

    // Refused: no --start, a tag twice over, --start without --wide.
    let out = dir.join("refused.csv");
    let o = out.to_str().unwrap();
    assert!(!cli(&["export", "--dir", d, "--wide", "7", "--end", "10", o]).0);
    let (_, text) = cli(&[
        "export", "--dir", d, "--wide", "7", "--start", "0", "--end", "10", "--tag", EXACT,
        "--tag", EXACT, o,
    ]);
    assert!(text.contains("two columns"), "{text}");
    assert!(!cli(&["export", "--dir", d, "--start", "0", o]).0);
    assert!(!out.exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `s` URL-encoded, as a query value.
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `settings` and `metadata` files longer than one `PUT /tags` batch load whole.
#[test]
fn files_larger_than_a_batch_load_into_a_server() {
    let dir = temp_dir("define-batches");
    let server = Server::start(&dir.join("data"));
    let n = 2_500;
    let file = dir.join("settings.jsonl");
    let lines: String = (0..n)
        .map(|i| {
            format!("{{\"tag\": \"t/{i:04}\", \"codec\": \"pla\", \"dev\": 1, \"step\": 0}}\n")
        })
        .collect();
    std::fs::write(&file, lines).unwrap();
    let out = ok(&[
        "settings",
        "--server",
        &server.url(),
        file.to_str().unwrap(),
    ]);
    assert!(
        out.contains(&format!("{n} tags' settings set, {n} of them new")),
        "{out}"
    );
    let meta = dir.join("meta.tsv");
    let lines: String = (0..n)
        .map(|i| format!("t/{i:04}\tTag {i}\tdegC\n"))
        .collect();
    std::fs::write(&meta, lines).unwrap();
    let out = ok(&[
        "metadata",
        "--server",
        &server.url(),
        meta.to_str().unwrap(),
    ]);
    assert!(out.contains(&format!("{n} tags' metadata set")), "{out}");
    let tags: Value = serde_json::from_str(&server.send("GET", "/tags", "")).unwrap();
    let tags = tags.as_array().unwrap();
    assert_eq!(tags.len(), n);
    assert_eq!(tags[n - 1]["description"], format!("Tag {}", n - 1));
    assert_eq!(tags[n - 1]["codec"], "pla");
    server.stop();
    std::fs::remove_dir_all(&dir).unwrap();
}
