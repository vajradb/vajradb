//! Scrapes `GET /metrics` while the server is written to, queried and sealing: every line is
//! valid text format, counters never go down, histograms are consistent, and the token check
//! guards it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use vajradb_server::{Config, Server};

const READ: &str = "read-token-0123456789abcdef0123456789abcdef";
const ADMIN: &str = "admin-token-0123456789abcdef0123456789abcde";

fn hex_sha256(s: &str) -> String {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, s.as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into()
}

/// Status, content type and body of a request with `token` (if any) and a JSON `body` (if
/// any).
fn call(method: &str, url: &str, token: Option<&str>, body: Option<&str>) -> (u16, String, String) {
    let auth = token.map(|t| format!("Bearer {t}"));
    let mut answer = match (method, body) {
        ("GET", _) => {
            let r = agent().get(url);
            let r = match &auth {
                Some(a) => r.header("authorization", a),
                None => r,
            };
            r.call()
        }
        (m, body) => {
            let a = agent();
            let r = match m {
                "POST" => a.post(url),
                "PUT" => a.put(url),
                _ => panic!("{m}"),
            };
            let r = r.header("content-type", "application/json");
            let r = match &auth {
                Some(a) => r.header("authorization", a),
                None => r,
            };
            r.send(body.unwrap_or(""))
        }
    }
    .unwrap();
    let kind = (answer.headers().get("content-type"))
        .map_or(String::new(), |v| v.to_str().unwrap().into());
    let text = answer.body_mut().read_to_string().unwrap();
    (answer.status().as_u16(), kind, text)
}

/// A scrape: each sample's name with its labels (as written) and its value, and each family's
/// type. Panics on a line that is not valid text format.
#[derive(Default)]
struct Scrape {
    samples: BTreeMap<String, f64>,
    types: BTreeMap<String, String>,
}

fn parse(text: &str) -> Scrape {
    let mut s = Scrape::default();
    let name_ok = |n: &str| {
        !n.is_empty()
            && !n.starts_with(|c: char| c.is_ascii_digit())
            && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# HELP ") {
            let (name, help) = rest.split_once(' ').expect(line);
            assert!(name_ok(name) && !help.is_empty(), "{line}");
        } else if let Some(rest) = line.strip_prefix("# TYPE ") {
            let (name, kind) = rest.split_once(' ').expect(line);
            assert!(name_ok(name), "{line}");
            assert!(["counter", "gauge", "histogram"].contains(&kind), "{line}");
            assert!(s.types.insert(name.into(), kind.into()).is_none(), "{line}");
        } else {
            let (key, value) = line.rsplit_once(' ').expect(line);
            let value: f64 = value.parse().expect(line);
            let name = key.split('{').next().unwrap();
            assert!(name_ok(name), "{line}");
            let labels = &key[name.len()..];
            if !labels.is_empty() {
                let inner = labels.strip_prefix('{').and_then(|l| l.strip_suffix('}'));
                for pair in inner.expect(line).split("\",") {
                    let (k, v) = pair.split_once("=\"").expect(line);
                    assert!(name_ok(k) && !v.contains('\n'), "{line}");
                }
            }
            let family = (s.types.keys())
                .filter(|f| name.starts_with(f.as_str()))
                .max_by_key(|f| f.len())
                .unwrap_or_else(|| panic!("no TYPE before {line}"));
            let suffix = &name[family.len()..];
            match s.types[family].as_str() {
                "histogram" => assert!(["_bucket", "_sum", "_count"].contains(&suffix), "{line}"),
                _ => assert_eq!(suffix, "", "{line}"),
            }
            assert!(s.samples.insert(key.into(), value).is_none(), "{line}");
        }
    }
    s
}

impl Scrape {
    fn get(&self, key: &str) -> f64 {
        *self.samples.get(key).unwrap_or_else(|| panic!("no {key}"))
    }

    /// Checks every histogram: buckets cumulative, by bound, and `+Inf` equal to the count.
    fn check_histograms(&self) {
        let mut buckets: BTreeMap<String, Vec<(f64, f64)>> = BTreeMap::new();
        for (key, &v) in &self.samples {
            let Some((name, labels)) = key.split_once("_bucket{") else {
                continue;
            };
            let (rest, le) = labels.rsplit_once("le=\"").unwrap();
            let le = le.trim_end_matches("\"}");
            let le: f64 = if le == "+Inf" {
                f64::INFINITY
            } else {
                le.parse().unwrap()
            };
            let rest = rest.trim_end_matches(',');
            let count = if rest.is_empty() {
                format!("{name}_count")
            } else {
                format!("{name}_count{{{rest}}}")
            };
            buckets.entry(count).or_default().push((le, v));
        }
        assert!(!buckets.is_empty());
        for (count, mut b) in buckets {
            b.sort_by(|x, y| x.0.total_cmp(&y.0));
            assert!(b.windows(2).all(|w| w[0].1 <= w[1].1), "{count}: {b:?}");
            assert_eq!(b.last().unwrap(), &(f64::INFINITY, self.get(&count)));
        }
    }
}

#[test]
fn scrape_under_load() {
    let tmp = std::env::temp_dir().join(format!("vajradb-metrics-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let tokens = format!("{} read\n{} admin\n", hex_sha256(READ), hex_sha256(ADMIN));
    std::fs::write(tmp.join("tokens"), tokens).unwrap();
    let config = Config {
        dir: tmp.join("data"),
        listen: "127.0.0.1:0".into(),
        seal_every: Duration::from_secs(1),
        tokens: Some(tmp.join("tokens")),
        ..Config::default()
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime.block_on(Server::open(config)).unwrap();
    let base = format!("http://{}", server.addr());
    std::thread::spawn(move || runtime.block_on(server.serve()).unwrap());

    // The token check, any role.
    assert_eq!(call("GET", &format!("{base}/metrics"), None, None).0, 401);
    assert_eq!(
        call("GET", &format!("{base}/metrics"), Some("x"), None).0,
        401
    );
    let (status, kind, _) = call("GET", &format!("{base}/metrics"), Some(READ), None);
    assert_eq!(status, 200);
    assert_eq!(kind, "text/plain; version=0.0.4; charset=utf-8");

    let tag = r#"{"tag":"a","codec":"swinging_door","dev":0.5}"#;
    let put = call("PUT", &format!("{base}/tags"), Some(ADMIN), Some(tag));
    assert_eq!(put.0, 204, "{put:?}");

    // Writes and queries on threads of their own, scraped meanwhile.
    let stop = Arc::new(AtomicBool::new(false));
    let load: Vec<_> = (0..2)
        .map(|k| {
            let (base, stop) = (base.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut t = 0;
                while !stop.load(Ordering::Relaxed) {
                    if k == 0 {
                        let points: Vec<String> = (0..50)
                            .map(|i| format!(r#"{{"tag":"a","t":{},"v":{}}}"#, t + i, i % 7))
                            .collect();
                        let body = format!("[{}]", points.join(","));
                        let w = call("POST", &format!("{base}/points"), Some(ADMIN), Some(&body));
                        assert_eq!(w.0, 204, "{w:?}");
                        t += 50;
                    } else {
                        let q = format!("{base}/recorded?tag=a&start=0&end=1000000000");
                        assert_eq!(call("GET", &q, Some(READ), None).0, 200);
                    }
                }
            })
        })
        .collect();

    let mut last: Option<Scrape> = None;
    let started = Instant::now();
    let mut sealed = false;
    while started.elapsed() < Duration::from_secs(60)
        && !(sealed && started.elapsed().as_secs() > 2)
    {
        let (status, _, text) = call("GET", &format!("{base}/metrics"), Some(READ), None);
        assert_eq!(status, 200);
        let now = parse(&text);
        now.check_histograms();
        if let Some(last) = &last {
            for (key, &v) in &last.samples {
                let name = key.split('{').next().unwrap();
                let family = now.types.keys().filter(|f| name.starts_with(f.as_str()));
                let kind = &now.types[family.max_by_key(|f| f.len()).unwrap()];
                if kind != "gauge" && !name.ends_with("_sum") {
                    assert!(now.get(key) >= v, "{key} went from {v} to {}", now.get(key));
                }
            }
        }
        sealed = now.get(r#"vajradb_seal_duration_seconds_count"#) > 0.0
            && now.get(r#"vajradb_archive_files{kind="data"}"#) > 0.0;
        last = Some(now);
        std::thread::sleep(Duration::from_millis(200));
    }
    stop.store(true, Ordering::Relaxed);
    for l in load {
        l.join().unwrap();
    }

    // A refused write: the tag is not in the catalog.
    let body = r#"[{"tag":"nope","t":1,"v":1}]"#;
    assert_eq!(
        call("POST", &format!("{base}/points"), Some(ADMIN), Some(body)).0,
        400
    );

    let (_, _, text) = call("GET", &format!("{base}/metrics"), Some(READ), None);
    let m = parse(&text);
    m.check_histograms();
    let positive = [
        r#"vajradb_write_requests_total{outcome="accepted"}"#,
        r#"vajradb_write_points_total{outcome="accepted"}"#,
        r#"vajradb_write_requests_total{outcome="refused"}"#,
        r#"vajradb_wal_write_duration_seconds_count"#,
        r#"vajradb_seal_duration_seconds_count"#,
        r#"vajradb_seal_files_written_total"#,
        r#"vajradb_seal_bytes_written_total"#,
        r#"vajradb_last_seal_timestamp_seconds"#,
        r#"vajradb_archive_files{kind="data"}"#,
        r#"vajradb_archive_bytes{kind="summary"}"#,
        r#"vajradb_archive_summary_memory_bytes"#,
        r#"vajradb_snapshot_tags"#,
        r#"vajradb_tags"#,
        r#"vajradb_http_request_duration_seconds_count{route="/points",method="POST",status="2xx"}"#,
        r#"vajradb_http_request_duration_seconds_count{route="/recorded",method="GET",status="2xx"}"#,
        r#"vajradb_http_request_duration_seconds_count{route="/points",method="POST",status="4xx"}"#,
        r#"vajradb_http_request_duration_seconds_count{route="/metrics",method="GET",status="4xx"}"#,
    ];
    for key in positive {
        assert!(m.get(key) > 0.0, "{key} in\n{text}");
    }
    assert_eq!(
        m.get(r#"vajradb_write_points_total{outcome="refused"}"#),
        1.0
    );
    assert_eq!(m.get("vajradb_tags"), 1.0);
    assert_eq!(m.get("vajradb_compaction_duration_seconds_count"), 0.0);
    if cfg!(target_os = "linux") {
        for key in [
            "process_cpu_seconds_total",
            "process_resident_memory_bytes",
            "process_virtual_memory_bytes",
            "process_threads",
            "process_open_fds",
            "process_max_fds",
            "process_start_time_seconds",
        ] {
            assert!(m.get(key) > 0.0, "{key} in\n{text}");
        }
        let start = m.get("process_start_time_seconds");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        assert!(
            (now.unwrap().as_secs_f64() - start).abs() < 3600.0,
            "{start}"
        );
    }
    if cfg!(unix) {
        let free = m.get("vajradb_volume_free_bytes");
        assert!(free > 0.0 && free <= m.get("vajradb_volume_size_bytes"));
    }
    let _ = std::fs::remove_dir_all(&tmp);
}
