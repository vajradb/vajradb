//! The HTTP queries' parameters, through a server run in this process: times as RFC 3339,
//! `/plot` by interval width, several tags in one query and Bad values as null, and many tags
//! defined in one `PUT /tags`.

use serde_json::{Value, json};
use vajradb::catalog::Unit;
use vajradb_server::{Config, Server};

/// A server on a fresh directory in `unit`, served on a thread of its own; its base URL. It
/// ends with the test process.
fn start(name: &str, unit: Unit) -> String {
    let dir = std::env::temp_dir().join(format!("vajradb-queries-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config = Config {
        dir,
        listen: "127.0.0.1:0".into(),
        unit: Some(unit),
        ..Config::default()
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime.block_on(Server::open(config)).unwrap();
    let base = format!("http://{}", server.addr());
    std::thread::spawn(move || runtime.block_on(server.serve()).unwrap());
    base
}

/// The status and body of `method path` with `body`.
fn http(base: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let url = format!("{base}{path}");
    let mut answer = match method {
        "GET" => agent.get(&url).call(),
        "PUT" => agent.put(&url).content_type("application/json").send(body),
        _ => agent.post(&url).content_type("application/json").send(body),
    }
    .unwrap();
    let text = (answer.body_mut().with_config().limit(1 << 30))
        .read_to_string()
        .unwrap();
    (answer.status().as_u16(), text)
}

/// The JSON answer to `GET path`, which must succeed.
fn get(base: &str, path: &str) -> Value {
    let (status, body) = http(base, "GET", path, "");
    assert_eq!(status, 200, "{path}: {body}");
    serde_json::from_str(&body).unwrap()
}

/// The status and message of `GET path`, which must fail.
fn refused(base: &str, path: &str) -> (u16, String) {
    let (status, body) = http(base, "GET", path, "");
    assert_ne!(status, 200, "{path}: {body}");
    (status, body)
}

/// Defines lossless tags `tags` and writes `t, t as value` at each of `times` to each, Good.
fn fill(base: &str, tags: &[&str], times: impl Iterator<Item = i64> + Clone) {
    for tag in tags {
        let def = json!({"tag": tag, "codec": "lossless"}).to_string();
        assert_eq!(http(base, "PUT", "/tags", &def).0, 204);
        let points: Vec<Value> = (times.clone())
            .map(|t| json!({"tag": tag, "t": t, "v": t as f64}))
            .collect();
        let (status, body) = http(base, "POST", "/points", &json!(points).to_string());
        assert_eq!(status, 204, "{body}");
    }
}

#[test]
fn times_as_rfc_3339() {
    let base = start("rfc3339", Unit::Seconds);
    fill(&base, &["a"], 0..100);
    let by_number = get(&base, "/recorded?tag=a&start=10&end=20");
    assert_eq!(by_number.as_array().unwrap().len(), 11);
    for (start, end) in [
        ("1970-01-01T00:00:10Z", "1970-01-01T00:00:20Z"),
        // An offset, URL-encoded ('+' is a space in a query string).
        ("1970-01-01T01:00:10%2B01:00", "1969-12-31T23:00:20-01:00"),
        // Finer than the unit: rounded inwards, start up and end down.
        ("1970-01-01T00:00:09.001Z", "1970-01-01T00:00:20.999Z"),
        // Mixed with a whole number.
        ("1970-01-01T00:00:10Z", "20"),
    ] {
        let q = format!("tag=a&start={start}&end={end}");
        assert_eq!(get(&base, &format!("/recorded?{q}")), by_number, "{q}");
    }
    let q = "tag=a&start=1970-01-01T00:00:10Z&end=1970-01-01T00:01:00Z";
    assert_eq!(
        get(&base, &format!("/interpolated?{q}&interval=10")),
        get(&base, "/interpolated?tag=a&start=10&end=60&interval=10")
    );
    assert_eq!(
        get(&base, &format!("/plot?{q}&intervals=5")),
        get(&base, "/plot?tag=a&start=10&end=60&intervals=5")
    );
    assert_eq!(
        get(&base, &format!("/time-weighted?{q}")),
        get(&base, "/time-weighted?tag=a&start=10&end=60")
    );
    assert_eq!(
        get(&base, &format!("/recorded?{q}&limit=3"))["next"],
        json!(13)
    );

    let (status, message) = refused(&base, "/recorded?tag=a&start=yesterday&end=20");
    assert_eq!(status, 400);
    assert!(
        message.contains("start") && message.contains("RFC 3339"),
        "{message}"
    );
    let (status, message) = refused(&base, "/recorded?tag=a&start=0&end=1.5");
    assert_eq!(status, 400);
    assert!(message.contains("end"), "{message}");
    // Beyond what 64 bits hold in nanoseconds is fine in seconds, but not this.
    let (status, _) = refused(&base, "/recorded?tag=a&start=0&end=99999-01-01T00:00:00Z");
    assert_eq!(status, 400);
}

#[test]
fn plot_by_interval_width() {
    let base = start("plot", Unit::Milliseconds);
    fill(&base, &["a"], (0..1000).map(|t| t * 7));
    let range = "tag=a&start=0&end=6999";
    for (width, count) in [(700, 10), (1000, 7), (3000, 3), (7000, 1), (1_000_000, 1)] {
        assert_eq!(
            get(&base, &format!("/plot?{range}&interval={width}")),
            get(&base, &format!("/plot?{range}&intervals={count}")),
            "{width}"
        );
    }
    // As RFC 3339, with Grafana's interval in milliseconds.
    assert_eq!(
        get(
            &base,
            "/plot?tag=a&start=1970-01-01T00:00:00Z&end=1970-01-01T00:00:06.999Z&interval=700"
        ),
        get(&base, &format!("/plot?{range}&intervals=10"))
    );
    for (q, why) in [
        ("interval=10&intervals=10", "either intervals"),
        ("", "either intervals"),
        ("interval=0", "positive"),
        ("interval=-5", "positive"),
        ("intervals=0", "from 1 to 250000"),
        ("intervals=250001", "from 1 to 250000"),
        // 250,001 intervals of one unit, one more than the bound.
        ("end=250000&interval=1", "too narrow"),
    ] {
        let q = if q.starts_with("end") {
            q.to_string()
        } else {
            format!("end=6999&{q}")
        };
        let (status, message) = refused(&base, &format!("/plot?tag=a&start=0&{q}"));
        assert_eq!(status, 400, "{q}");
        assert!(message.contains(why), "{q}: {message}");
    }
    // At the bound exactly.
    let at = get(&base, "/plot?tag=a&start=0&end=249999&interval=1");
    assert_eq!(at.as_array().unwrap().len(), 1000);
}

#[test]
fn several_tags_in_one_query() {
    let base = start("tags", Unit::Milliseconds);
    fill(&base, &["site/a"], 0..100);
    fill(&base, &["site/b"], 50..150);
    let (a, b) = ("tag=site%2Fa", "tag=site%2Fb");
    for query in [
        "recorded?start=0&end=200",
        "recorded?start=0&end=200&limit=30",
        "interpolated?start=-10&end=200&interval=7",
        "plot?start=0&end=200&intervals=5",
        "plot?start=0&end=200&interval=50",
        "time-weighted?start=0&end=200",
    ] {
        // One tag answers as it always has; several, an object of those answers by tag.
        let both = get(&base, &format!("/{query}&{a}&{b}"));
        let want = json!({
            "site/a": get(&base, &format!("/{query}&{a}")),
            "site/b": get(&base, &format!("/{query}&{b}")),
        });
        assert_eq!(both, want, "{query}");
    }

    // Pages are per tag: each continues from its own `next`, as for one tag alone.
    let page = get(
        &base,
        &format!("/recorded?{a}&{b}&start=0&end=200&limit=30"),
    );
    assert_eq!(page["site/a"]["next"], json!(30));
    assert_eq!(page["site/b"]["next"], json!(80));
    for (tag, q, n) in [("site/a", a, 100), ("site/b", b, 100)] {
        let mut points = page[tag]["points"].as_array().unwrap().clone();
        let mut next = page[tag]["next"].clone();
        while let Some(start) = next.as_i64() {
            let p = get(
                &base,
                &format!("/recorded?{q}&start={start}&end=200&limit=30"),
            );
            points.extend(p["points"].as_array().unwrap().iter().cloned());
            next = p["next"].clone();
        }
        assert_eq!(points.len(), n, "{tag}");
        assert_eq!(
            json!(points),
            get(&base, &format!("/recorded?{q}&start=0&end=200"))
        );
    }

    let many: String = (0..101).map(|i| format!("&tag=t{i}")).collect();
    for (q, status, why) in [
        (
            format!("recorded?{a}&{a}&start=0&end=9"),
            400,
            "given twice",
        ),
        (
            format!("recorded?start=0&end=9{many}"),
            400,
            "at most 100 tags",
        ),
        ("recorded?start=0&end=9".into(), 400, "tag is missing"),
        (format!("recorded?{a}&end=9"), 400, "start is missing"),
        (
            format!("recorded?{a}&start=0&end=9&limit=x"),
            400,
            "limit must be a whole number",
        ),
        (
            format!("recorded?{a}&tag=nope&start=0&end=9"),
            404,
            "no tag \"nope\"",
        ),
        // The bounds hold for all the tags together.
        (
            format!("recorded?{a}&{b}&start=0&end=9&limit=500001"),
            400,
            "from 1 to 500000",
        ),
        (
            format!("interpolated?{a}&{b}&start=0&end=999999&interval=2"),
            200,
            "",
        ),
        (
            format!("interpolated?{a}&{b}&start=0&end=999999&interval=1"),
            400,
            "all tags together",
        ),
        (
            format!("plot?{a}&{b}&start=0&end=9&intervals=125000"),
            200,
            "",
        ),
        (
            format!("plot?{a}&{b}&start=0&end=9&intervals=125001"),
            400,
            "all tags together",
        ),
    ] {
        let (got, message) = http(&base, "GET", &format!("/{q}"), "");
        assert_eq!(got, status, "{q}: {message}");
        assert!(message.contains(why), "{q}: {message}");
    }
}

#[test]
fn bad_values_as_null() {
    let base = start("bad", Unit::Milliseconds);
    const BAD: u32 = 0x8000_0000;
    for tag in ["lossless", "door"] {
        let def = match tag {
            "door" => json!({"tag": tag, "codec": "swinging_door", "dev": 0.5}),
            _ => json!({"tag": tag, "codec": "lossless"}),
        };
        assert_eq!(http(&base, "PUT", "/tags", &def.to_string()).0, 204);
        // Bad from 40 to 59, and at the last point.
        let points: Vec<Value> = (0..100)
            .map(|t| {
                let q = if (40..60).contains(&t) || t == 99 {
                    BAD
                } else {
                    0
                };
                json!({"tag": tag, "t": t, "v": 10.0 + t as f64, "q": q})
            })
            .collect();
        let (status, body) = http(&base, "POST", "/points", &json!(points).to_string());
        assert_eq!(status, 204, "{body}");
    }
    let is_bad = |p: &Value| p["q"].as_u64().unwrap() >= BAD as u64;
    // A Bad point's value is null with bad=null, as stored without; nothing else changes.
    let check = |stored: &Value, null: &Value| {
        let (stored, null) = (stored.as_array().unwrap(), null.as_array().unwrap());
        assert_eq!(stored.len(), null.len());
        assert!(stored.iter().any(is_bad));
        for (s, n) in stored.iter().zip(null) {
            assert_eq!((&s["t"], &s["q"]), (&n["t"], &n["q"]));
            if is_bad(s) {
                assert!(s["v"].is_number() && n["v"].is_null(), "{s} {n}");
            } else {
                assert_eq!(s["v"], n["v"]);
            }
        }
    };
    for tag in ["lossless", "door"] {
        for q in [
            format!("recorded?tag={tag}&start=0&end=99"),
            format!("plot?tag={tag}&start=0&end=99&intervals=10"),
        ] {
            let stored = get(&base, &format!("/{q}"));
            assert_eq!(stored, get(&base, &format!("/{q}&bad=stored")));
            check(&stored, &get(&base, &format!("/{q}&bad=null")));
        }
        let q = format!("recorded?tag={tag}&start=0&end=99&limit=50&bad=null");
        let page = get(&base, &format!("/{q}"));
        check(
            &get(
                &base,
                &format!("/recorded?tag={tag}&start=0&end=99&limit=50"),
            )["points"],
            &page["points"],
        );
        let s = get(&base, &format!("/snapshot?tag={tag}"));
        assert_eq!(s["v"], json!(109.0));
        let s = get(&base, &format!("/snapshot?tag={tag}&bad=null"));
        assert_eq!(
            (&s["t"], &s["v"], &s["q"]),
            (&json!(99), &Value::Null, &json!(BAD))
        );
    }
    // With several tags, and refused if neither null nor stored.
    let both = get(
        &base,
        "/recorded?tag=lossless&tag=door&start=0&end=99&bad=null",
    );
    check(
        &get(&base, "/recorded?tag=door&start=0&end=99"),
        &both["door"],
    );
    for q in ["recorded?tag=door&start=0&end=99", "snapshot?tag=door"] {
        let (status, message) = refused(&base, &format!("/{q}&bad=zero"));
        assert_eq!(status, 400, "{q}");
        assert!(message.contains("null or stored"), "{message}");
    }
}

#[test]
fn stats_per_interval_and_over_the_range() {
    let base = start("stats", Unit::Seconds);
    fill(&base, &["a", "b"], 0..100);
    // v = t, one point a second: [0, 50) and [50, 99].
    let halves = get(&base, "/stats?tag=a&start=0&end=99&interval=50");
    assert_eq!(
        halves,
        json!([
            {"t": 0, "t_end": 50, "count": 50, "event_average": 24.5, "time_average": 25.0,
             "min": 0.0, "min_t": 0, "max": 49.0, "max_t": 49, "range": 49.0,
             "std_dev": (2499.0f64 / 12.0).sqrt(), "percent_good": 100.0},
            {"t": 50, "t_end": 99, "count": 50, "event_average": 74.5, "time_average": 74.5,
             "min": 50.0, "min_t": 50, "max": 99.0, "max_t": 99, "range": 49.0,
             "std_dev": (2499.0f64 / 12.0).sqrt(), "percent_good": 100.0},
        ])
    );
    // Without an interval, one row; as RFC 3339; several tags, each as alone.
    let whole = get(&base, "/stats?tag=a&start=0&end=99");
    assert_eq!(whole.as_array().unwrap().len(), 1);
    assert_eq!(whole[0]["count"], 100);
    assert_eq!(whole[0]["time_average"], 49.5);
    assert_eq!(
        get(
            &base,
            "/stats?tag=a&start=1970-01-01T00:00:00Z&end=1970-01-01T00:01:39Z"
        ),
        whole
    );
    let both = get(&base, "/stats?tag=a&tag=b&start=0&end=99&interval=50");
    assert_eq!(both["a"], halves);
    assert_eq!(
        both["b"],
        get(&base, "/stats?tag=b&start=0&end=99&interval=50")
    );
    // Beyond the points: nothing to cover.
    let after = get(&base, "/stats?tag=a&start=200&end=300");
    assert_eq!(after[0]["count"], 0);
    assert_eq!(after[0]["time_average"], Value::Null);
    assert_eq!(after[0]["percent_good"], 0.0);

    for (q, message) in [
        ("tag=a&start=10&end=0", "start <= end"),
        ("tag=a&start=0&end=99&interval=0", "positive"),
        ("tag=a&start=0&end=1000000&interval=1", "at most"),
        (
            "tag=a&tag=b&start=0&end=200000&interval=1",
            "all tags together",
        ),
    ] {
        let (status, body) = refused(&base, &format!("/stats?{q}"));
        assert_eq!(status, 400, "{q}");
        assert!(body.contains(message), "{q}: {body}");
    }
    assert_eq!(refused(&base, "/stats?tag=nope&start=0&end=1").0, 404);
}

#[test]
fn wide_tables_answer_as_each_tag_interpolated() {
    let base = start("wide", Unit::Milliseconds);
    fill(&base, &["a"], 0..100);
    // `b` sparser, from 20, with an Uncertain and a Bad stretch; `c/held` a step tag.
    fill(&base, &["b"], (20..100).step_by(7));
    let def = json!({"tag": "c/held", "codec": "deadband", "dev": 0.5}).to_string();
    assert_eq!(http(&base, "PUT", "/tags", &def).0, 204);
    let points = json!([
        {"tag": "b", "t": 41, "v": 3.0, "q": 0x4000_0000u32},
        {"tag": "b", "t": 60, "v": 0.0, "q": 0x8000_0000u32},
        {"tag": "c/held", "t": 10, "v": 1.0},
        {"tag": "c/held", "t": 50, "v": 4.0},
        {"tag": "c/held", "t": 90, "v": 4.0},
    ]);
    assert_eq!(http(&base, "POST", "/points", &points.to_string()).0, 204);

    let tags = ["a", "b", "c/held"];
    let q = "tag=a&tag=b&tag=c%2Fheld&start=0&end=95&interval=5";
    let wide = get(&base, &format!("/wide?{q}"));
    let rows = wide.as_array().unwrap();
    assert_eq!(rows.len(), 20);
    for tag in tags {
        let one = get(
            &base,
            &format!(
                "/interpolated?tag={}&start=0&end=95&interval=5",
                tag.replace('/', "%2F")
            ),
        );
        for (row, p) in rows.iter().zip(one.as_array().unwrap()) {
            assert_eq!(row["t"], p["t"]);
            assert_eq!(row[tag], p["v"], "{tag} at {}", p["t"]);
            assert_eq!(row[format!("{tag}.q")], p["q"], "{tag} at {}", p["t"]);
        }
    }
    // Before `b`'s first point both are null; at its Bad point (60) the value is null.
    assert_eq!(
        (&rows[1]["b"], &rows[1]["b.q"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(rows[12]["b.q"], 0x8000_0000u32);
    assert_eq!(rows[12]["b"], Value::Null);

    // CSV: the same rows, a missing value empty.
    let (status, csv) = http(&base, "GET", &format!("/wide?{q}&format=csv"), "");
    assert_eq!(status, 200, "{csv}");
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines[0], "t,a,a.q,b,b.q,c/held,c/held.q");
    assert_eq!(lines.len(), 21);
    for (line, row) in lines[1..].iter().zip(rows) {
        let mut want = row["t"].to_string();
        for tag in tags {
            let text = |v: &Value| v.as_f64().map_or(String::new(), |x| format!("{x:?}"));
            let q = &row[format!("{tag}.q")];
            want += &format!(
                ",{},{}",
                text(&row[tag]),
                q.as_u64().map_or(String::new(), |q| q.to_string())
            );
        }
        assert_eq!(*line, want);
    }

    for (q, status, message) in [
        ("tag=a&start=0&end=10", 400, "interval"),
        ("tag=a&start=10&end=0&interval=1", 400, "start <= end"),
        (
            "tag=a&tag=b&start=0&end=600000&interval=1",
            400,
            "all tags together",
        ),
        ("tag=a&tag=a.q&start=0&end=10&interval=1", 400, "a.q"),
        ("tag=t&start=0&end=10&interval=1", 400, "\"t\""),
        ("tag=nope&start=0&end=10&interval=1", 404, "no tag"),
        ("tag=a&start=0&end=10&interval=1&format=xml", 400, "format"),
    ] {
        let (got, body) = refused(&base, &format!("/wide?{q}"));
        assert_eq!(got, status, "{q}: {body}");
        assert!(body.contains(message), "{q}: {body}");
    }
}

#[test]
fn many_tags_defined_in_one_request() {
    let base = start("define", Unit::Milliseconds);
    let tags = |base: &str| {
        let t = get(base, "/tags");
        let t = t.as_array().unwrap();
        t.iter()
            .map(|t| t["tag"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    // Applied in order: a tag defined earlier in the list takes metadata alone after.
    let list = json!([
        {"tag": "a", "codec": "lossless"},
        {"tag": "b", "codec": "swinging_door", "dev": 0.5},
        {"tag": "a", "unit": "degC"},
        {"tag": "b", "description": "flow"},
    ]);
    let (status, body) = http(&base, "PUT", "/tags", &list.to_string());
    assert_eq!(status, 204, "{body}");
    assert_eq!(tags(&base), ["a", "b"]);
    let all = get(&base, "/tags");
    assert_eq!(all[0]["unit"], "degC");
    assert_eq!(all[1]["description"], "flow");
    assert_eq!(all[1]["dev"], 0.5);

    // All or none, the refused entry named by its index and tag.
    for (bad, status, says) in [
        (json!({"tag": "d", "codec": "nope"}), 400, "no codec"),
        (json!({"tag": "d", "unit": "degC"}), 404, "give a codec"),
        (
            json!({"tag": "d", "codec": "pla", "dev": -1}),
            400,
            "dev must be",
        ),
        (
            json!({"tag": "", "codec": "lossless"}),
            400,
            "not a valid tag name",
        ),
    ] {
        let list = json!([{"tag": "c", "codec": "lossless"}, {"tag": "a", "unit": "K"}, bad]);
        let (s, body) = http(&base, "PUT", "/tags", &list.to_string());
        assert_eq!(s, status, "{body}");
        assert!(body.starts_with("entry 2 ("), "{body}");
        assert!(body.contains(says), "{body}");
        assert_eq!(tags(&base), ["a", "b"]);
        assert_eq!(get(&base, "/tags")[0]["unit"], "degC");
    }

    // A single object answers as before, unnamed.
    let (s, body) = http(&base, "PUT", "/tags", r#"{"tag": "d", "codec": "nope"}"#);
    assert_eq!((s, body.as_str()), (400, r#"no codec "nope""#));

    // Up to the bound in one request, and no more.
    let many: Vec<Value> = (0..10_000)
        .map(|i| json!({"tag": format!("many/{i:05}"), "codec": "lossless", "description": "x".repeat(200)}))
        .collect();
    let (s, body) = http(&base, "PUT", "/tags", &json!(many).to_string());
    assert_eq!(s, 204, "{body}");
    assert_eq!(tags(&base).len(), 10_002);
    let more: Vec<Value> = (0..10_001)
        .map(|i| json!({"tag": format!("more/{i}"), "codec": "lossless"}))
        .collect();
    let (s, body) = http(&base, "PUT", "/tags", &json!(more).to_string());
    assert_eq!(s, 400, "{body}");
    assert!(body.contains("at most 10000"), "{body}");
    assert_eq!(tags(&base).len(), 10_002);
}
