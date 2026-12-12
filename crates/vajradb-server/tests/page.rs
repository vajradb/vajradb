//! The web page: its files are served at `/` and `/ui/` without a token, with their content
//! types, and the API requests its JavaScript makes answer as it expects, without tokens and
//! with a read-only one, and the subscription it opens delivers a new reading as it reads
//! it. A browser does not run here; docs/user/web.md says what the page does.

use std::io::{BufRead, BufReader};

use serde_json::Value;
use vajradb::catalog::Unit;
use vajradb_server::{Config, Server};

const READ: &str = "read-token-0123456789abcdef0123456789abcdef";
const ADMIN: &str = "admin-token-0123456789abcdef0123456789abcde";
const TAG: &str = "plant/area1/TI-101";
const HELD: &str = "zone/LT-102";

fn hex_sha256(s: &str) -> String {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, s.as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Serves a server on `dir`, in this process, and returns its base URL.
fn start(dir: &std::path::Path, tokens: Option<std::path::PathBuf>, unit: Unit) -> String {
    let config = Config {
        dir: dir.into(),
        listen: "127.0.0.1:0".into(),
        tokens,
        unit: Some(unit),
        ..Config::default()
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime.block_on(Server::open(config)).unwrap();
    let base = format!("http://{}", server.addr());
    std::thread::spawn(move || runtime.block_on(server.serve()).unwrap());
    base
}

struct Answer {
    status: u16,
    content_type: String,
    unit: Option<String>,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        assert_eq!(self.status, 200, "{}", self.body);
        serde_json::from_str(&self.body).unwrap()
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into()
}

fn get(base: &str, path: &str, token: Option<&str>) -> Answer {
    let mut r = agent().get(format!("{base}/{path}"));
    if let Some(t) = token {
        r = r.header("Authorization", format!("Bearer {t}"));
    }
    let mut a = r.call().unwrap();
    let header = |name: &str| (a.headers().get(name)).map(|v| v.to_str().unwrap().to_string());
    let content_type = header("content-type").unwrap_or_default();
    let unit = header("vajradb-time-unit");
    Answer {
        status: a.status().as_u16(),
        content_type,
        unit,
        body: a.body_mut().read_to_string().unwrap(),
    }
}

fn send(base: &str, method: &str, path: &str, token: Option<&str>, body: Value) {
    let mut r = ureq::http::Request::builder()
        .method(method)
        .uri(format!("{base}/{path}"))
        .header("Content-Type", "application/json");
    if let Some(t) = token {
        r = r.header("Authorization", format!("Bearer {t}"));
    }
    let r = r.body(body.to_string()).unwrap();
    let status = agent().run(r).unwrap().status().as_u16();
    assert_eq!(status, 204, "{method} {path}");
}

/// The page, its script and its stylesheet, each with its content type and the page's policy.
fn files_are_served(base: &str) {
    let script = include_str!("../src/page/app.js");
    for (path, content_type, has) in [
        ("", "text/html", "ui/app.js"),
        ("ui/app.js", "text/javascript", "vajradb-time-unit"),
        ("ui/style.css", "text/css", "prefers-color-scheme"),
    ] {
        let a = get(base, path, None);
        assert_eq!(a.status, 200, "/{path}");
        assert!(
            a.content_type.starts_with(content_type),
            "/{path}: {}",
            a.content_type
        );
        assert!(a.body.contains(has), "/{path}");
        if path == "ui/app.js" {
            assert_eq!(a.body, script);
        }
    }
    let page = agent().get(format!("{base}/")).call().unwrap();
    let policy = page.headers().get("content-security-policy").unwrap();
    assert!(policy.to_str().unwrap().contains("default-src 'self'"));
}

/// Defines the tag and writes Good, Bad, Uncertain and Good readings, at times in `unit` that
/// a JavaScript number cannot hold exactly when `unit` is nanoseconds.
fn fill(base: &str, admin: Option<&str>, t0: i64) {
    send(
        base,
        "PUT",
        "tags",
        admin,
        serde_json::json!({"tag": TAG, "codec": "lossless", "description": "Boiler 1 outlet",
            "unit": "degC", "labels": {"area": "1"}}),
    );
    let readings: Vec<Value> = (0..10)
        .map(|i| {
            let q: u32 = match i {
                4 => 0x8000_0000,
                6 => 0x4000_0000,
                _ => 0,
            };
            serde_json::json!({"tag": TAG, "t": t0 + i, "v": 20.0 + i as f64, "q": q})
        })
        .collect();
    send(base, "POST", "points", admin, Value::Array(readings));

    // A held tag: 1.0 from t0 to t0 + 10, then 5.0.
    send(
        base,
        "PUT",
        "tags",
        admin,
        serde_json::json!({"tag": HELD, "codec": "deadband", "dev": 0.5}),
    );
    let readings = serde_json::json!([{"tag": HELD, "t": t0, "v": 1.0}, {"tag": HELD, "t": t0 + 10, "v": 5.0}]);
    send(base, "POST", "points", admin, readings);
}

/// Makes the requests `app.js` makes, as it makes them, and checks the answers are what it
/// reads from them.
fn requests_answer(base: &str, token: Option<&str>, unit: &str, t0: i64) {
    let script = include_str!("../src/page/app.js");
    let request = |path: &str| {
        // The script asks for each endpoint this test does.
        let endpoint = &path[..=path.find('?').unwrap()];
        assert!(
            script.contains(endpoint),
            "app.js does not ask for {endpoint}"
        );
        get(base, path, token)
    };

    // The unit, from a single tag.
    let a = request("tags?limit=1");
    assert_eq!(a.unit.as_deref(), Some(unit));
    assert_eq!(a.json()["tags"].as_array().unwrap().len(), 1);

    // The tree: a path, then its tags with their settings and metadata.
    let root = request("browse?limit=1000&path=").json();
    assert_eq!(root["paths"][0]["path"], "plant");
    assert_eq!(root["paths"][0]["tags"], 1);
    let area = request("browse?limit=1000&path=plant%2Farea1").json();
    let tag = &area["tags"][0];
    assert_eq!(tag["tag"], TAG);
    assert_eq!(tag["description"], "Boiler 1 outlet");
    assert_eq!(tag["unit"], "degC");
    assert_eq!(tag["labels"]["area"], "1");
    assert_eq!(tag["codec"], "lossless");
    assert!(tag["max_gap"].is_number());

    // Search, and a link naming the tag.
    let found = request("tags?limit=100&search=ti-101").json();
    assert_eq!(found["tags"][0]["tag"], TAG);
    assert_eq!(found["truncated"], false);
    let found = request("tags?limit=10000&search=plant%2Farea1%2FTI-101").json();
    assert_eq!(found["tags"][0]["tag"], TAG);
    // A link opens the folders above its tag, each the path of the one before plus a name, and
    // types its `search=` text in the search box.
    let plant = request("browse?limit=1000&path=plant").json();
    assert_eq!(plant["paths"][0]["path"], "plant/area1");
    assert!(script.contains("reveal(trend[0].tag)"));
    assert!(script.contains("p.get(\"search\")"));

    // The current value, and none for a tag without one.
    let now = request("snapshot?bad=null&tag=plant%2Farea1%2FTI-101").json();
    assert_eq!(
        (now["v"].as_f64(), now["q"].as_u64()),
        (Some(29.0), Some(0))
    );
    assert_eq!(request("snapshot?tag=plant%2Fnone").status, 404);

    // The trend: Bad and Uncertain points carry their quality.
    let range = format!("tag=plant%2Farea1%2FTI-101&start={t0}&end={}", t0 + 9);
    let answer = request(&format!("plot?{range}&intervals=600&bad=null"));
    let plot = answer.json();
    let qualities: Vec<u64> = (plot.as_array().unwrap().iter())
        .map(|p| p["q"].as_u64().unwrap())
        .collect();
    assert!(qualities.contains(&0x8000_0000), "{plot}");
    assert!(qualities.contains(&0x4000_0000), "{plot}");
    // A Bad value is null, every other a number.
    for p in plot.as_array().unwrap() {
        let bad = p["q"].as_u64().unwrap() >= 0x8000_0000;
        assert_eq!(p["v"].is_null(), bad, "{p}");
    }
    // Ten readings within 9 units: below a millisecond in `ns`, which the trend zooms into.
    // Their times are exact in the body, as the script reads them, in order.
    let times: Vec<String> = (plot.as_array().unwrap().iter())
        .map(|p| format!("\"t\":{}", p["t"]))
        .collect();
    assert_eq!(times.len(), 10, "{plot}");
    let mut rest = answer.body.as_str();
    for (k, t) in times.iter().enumerate() {
        assert!(t.ends_with(&(t0 + k as i64).to_string()), "{t}");
        rest = &rest[rest.find(t.as_str()).expect(t) + t.len()..];
    }

    // A second tag on the trend: asked for alone, as the first.
    let held = request(&format!(
        "plot?tag=zone%2FLT-102&start={t0}&end={}&intervals=600&bad=null",
        t0 + 20
    ));
    assert_eq!(held.json().as_array().unwrap().len(), 2, "{}", held.body);

    // The value in force at a trend's start: held between stored points, none after the
    // last one, where the current value, no later, is in force.
    let at = |t: i64| {
        let a = request(&format!(
            "interpolated?tag=zone%2FLT-102&start={t}&end={t}&interval=1"
        ));
        assert!(a.body.contains(&format!("\"t\":{t}")), "{}", a.body);
        a.json()[0].clone()
    };
    let held = at(t0 + 5);
    assert_eq!(
        (held["v"].as_f64(), held["q"].as_u64()),
        (Some(1.0), Some(0))
    );
    assert!(at(t0 + 20)["q"].is_null());
    let now = request("snapshot?bad=null&tag=zone%2FLT-102");
    assert!(
        now.body.contains(&format!("\"t\":{}", t0 + 10)),
        "{}",
        now.body
    );
    assert_eq!(now.json()["v"].as_f64(), Some(5.0));

    // Recorded values in pages: the times and `next` are exact in the body, as the script
    // reads them, and the pages together are every reading.
    let mut start = t0.to_string();
    let mut times = vec![];
    loop {
        let a = request(&format!(
            "recorded?tag=plant%2Farea1%2FTI-101&start={start}&end={}&limit=4&bad=null",
            t0 + 9
        ));
        let page = a.json();
        for p in page["points"].as_array().unwrap() {
            let t = p["t"].as_i64().unwrap();
            assert!(a.body.contains(&format!("\"t\":{t}")));
            times.push(t);
        }
        match page["next"].as_i64() {
            Some(next) => {
                assert!(a.body.contains(&format!("\"next\":{next}")));
                start = next.to_string();
            }
            None => break,
        }
    }
    assert_eq!(times, (t0..t0 + 10).collect::<Vec<_>>());
}

/// Opens the subscription the script opens for a trend of both tags, as it opens it, writes a
/// reading and checks it arrives as a `reading` event with its time exact in the data.
fn subscription_answers(base: &str, token: Option<&str>, admin: Option<&str>, t0: i64) {
    let script = include_str!("../src/page/app.js");
    assert!(
        script.contains("\"subscribe?\""),
        "app.js does not subscribe"
    );
    assert!(script.contains("\"tag=\" + enc(t)"));
    let mut r = agent().get(format!(
        "{base}/subscribe?tag=plant%2Farea1%2FTI-101&tag=zone%2FLT-102"
    ));
    if let Some(t) = token {
        r = r.header("Authorization", format!("Bearer {t}"));
    }
    let answer = r.call().unwrap();
    assert_eq!(answer.status().as_u16(), 200);
    let mut events = BufReader::new(answer.into_body().into_reader());
    let t = t0 + 20;
    let reading = serde_json::json!([{"tag": TAG, "t": t, "v": 31.5, "q": 0}]);
    send(base, "POST", "points", admin, reading);
    // The script reads `event:` and `data:` lines up to a blank line.
    let (mut event, mut data) = (String::new(), String::new());
    loop {
        let mut line = String::new();
        assert!(events.read_line(&mut line).unwrap() > 0, "the stream ended");
        let line = line.trim_end();
        if let Some(e) = line.strip_prefix("event:") {
            event = e.trim().into();
        } else if let Some(d) = line.strip_prefix("data:") {
            data = d.trim().into();
        } else if line.is_empty() && !data.is_empty() {
            break;
        }
    }
    assert_eq!(event, "reading");
    assert!(data.contains(&format!("\"t\":{t}")), "{data}");
    let r: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(
        (r["tag"].as_str(), r["v"].as_f64()),
        (Some(TAG), Some(31.5))
    );
    assert!(r.get("late").is_none(), "{data}");
}

#[test]
fn page_without_tokens() {
    let tmp = std::env::temp_dir().join(format!("vajradb-page-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let base = start(&tmp, None, Unit::Milliseconds);
    files_are_served(&base);
    let t0 = 1_765_190_400_000;
    fill(&base, None, t0);
    requests_answer(&base, None, "ms", t0);
    subscription_answers(&base, None, None, t0);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn page_with_a_read_token() {
    let tmp = std::env::temp_dir().join(format!("vajradb-page-tokens-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let tokens = format!("{} read\n{} admin\n", hex_sha256(READ), hex_sha256(ADMIN));
    std::fs::write(tmp.join("tokens"), tokens).unwrap();
    let base = start(
        &tmp.join("data"),
        Some(tmp.join("tokens")),
        Unit::Nanoseconds,
    );

    // The page's files need no token; the data does.
    files_are_served(&base);
    let a = get(&base, "tags?limit=1", None);
    assert_eq!(a.status, 401);
    assert_eq!(get(&base, "tags?limit=1", Some("wrong")).status, 401);

    // Nanoseconds past 2^53, which the script keeps as text.
    let t0 = 1_765_190_400_000_000_001;
    fill(&base, Some(ADMIN), t0);
    requests_answer(&base, Some(READ), "ns", t0);
    subscription_answers(&base, Some(READ), Some(ADMIN), t0);
    let _ = std::fs::remove_dir_all(&tmp);
}
