//! Starts the server binary (without Flight SQL), writes points over HTTP, and drives `/mcp`
//! as an MCP client would: initialize, the initialized notification, tools/list, and every
//! tool through tools/call, comparing the answers with the HTTP API's; pages through recorded
//! and interpolated values; and checks that with tokens a call needs a valid one, and that
//! the tools offered and allowed follow the token's role: reads, writing readings, defining
//! tags.
#![cfg(unix)]

#[path = "../../../tests/first_lines.rs"]
mod first_lines;
use first_lines::first_lines;

use std::path::Path;
use std::process::{Child, Command, Stdio};

use serde_json::{Value, json};

const VERSION: &str = "2025-11-25";

/// Starts the server with `args`; returns it and its address.
fn start(dir: &Path, args: &[&str]) -> (Child, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_vajradb-server"))
        .args(["--dir", dir.to_str().unwrap(), "--listen", "127.0.0.1:0"])
        .args(["--seal-every", "100000"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let line = first_lines(&mut child, 1).remove(0);
    let addr = line.trim().strip_prefix("listening on ").unwrap();
    (child, format!("http://{addr}"))
}

/// Stops the server; it seals on the way out.
fn stop(mut child: Child) {
    let pid = child.id().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(child.wait().unwrap().success());
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into()
}

fn http(method: &str, url: &str, body: &str) -> String {
    let mut answer = match method {
        "GET" => agent().get(url).call(),
        "PUT" => agent()
            .put(url)
            .header("Content-Type", "application/json")
            .send(body),
        _ => agent()
            .post(url)
            .header("Content-Type", "application/json")
            .send(body),
    }
    .unwrap();
    let status = answer.status().as_u16();
    let text = answer.body_mut().read_to_string().unwrap();
    assert!(status < 300, "{method} {url}: {status} {text}");
    text
}

/// POSTs one JSON-RPC message to `/mcp` with the headers a Streamable HTTP client sends;
/// returns the status and the body (null if empty).
fn post(base: &str, token: Option<&str>, headers: &[(&str, &str)], body: Value) -> (u16, Value) {
    let mut request = agent()
        .post(format!("{base}/mcp"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream");
    for (k, v) in headers {
        request = request.header(*k, *v);
    }
    if let Some(t) = token {
        request = request.header("Authorization", format!("Bearer {t}"));
    }
    let mut answer = request.send(body.to_string()).unwrap();
    let status = answer.status().as_u16();
    let text = answer.body_mut().read_to_string().unwrap();
    let body = if text.is_empty() {
        Value::Null
    } else if status == 200 {
        serde_json::from_str(&text).unwrap()
    } else {
        Value::String(text)
    };
    (status, body)
}

/// A request after initialization: its result, which must not be an error.
fn rpc(base: &str, token: Option<&str>, method: &str, params: Value) -> Value {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let (status, answer) = post(base, token, &[("MCP-Protocol-Version", VERSION)], body);
    assert_eq!(status, 200, "{method}: {answer}");
    assert!(answer["error"].is_null(), "{method}: {answer}");
    answer["result"].clone()
}

/// Calls a tool; returns its structured answer, checking that the text block carries the same.
fn call(base: &str, name: &str, arguments: Value) -> Value {
    let r = rpc(
        base,
        None,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    );
    assert_eq!(r["isError"], json!(false), "{name}: {r}");
    let text: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, r["structuredContent"]);
    r["structuredContent"].clone()
}

/// A tool's error message.
fn fails(base: &str, name: &str, arguments: Value) -> String {
    let r = rpc(
        base,
        None,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    );
    assert_eq!(r["isError"], json!(true), "{name}: {r}");
    r["content"][0]["text"].as_str().unwrap().to_string()
}

fn reading(t: i64) -> f64 {
    50.0 + 10.0 * (t as f64 / 40.0).sin() + 0.2 * ((t * 7919) % 11) as f64 / 11.0
}

/// Bad from 400 to 450.
fn quality(t: i64) -> u32 {
    if (400..450).contains(&t) {
        0x8000_0000
    } else {
        0
    }
}

fn write(base: &str, times: std::ops::Range<i64>) {
    let points: Vec<String> = times
        .flat_map(|t| {
            ["exact", "door"].map(|tag| {
                format!(
                    r#"{{"tag":"{tag}","t":{t},"v":{},"q":{}}}"#,
                    reading(t),
                    quality(t)
                )
            })
        })
        .collect();
    http(
        "POST",
        &format!("{base}/points"),
        &format!("[{}]", points.join(",")),
    );
}

/// The HTTP API's points with a Bad value as null, as MCP gives them.
fn nulled(points: Value) -> Value {
    let mut points = points;
    for p in points.as_array_mut().unwrap() {
        if p["q"].as_u64().is_some_and(|q| q >= 0x8000_0000) {
            p["v"] = Value::Null;
        }
    }
    points
}

fn get(base: &str, path: &str) -> Value {
    serde_json::from_str(&http("GET", &format!("{base}{path}"), "")).unwrap()
}

#[test]
fn mcp_answers_as_the_http_api() {
    let tmp = std::env::temp_dir().join(format!("vajradb-mcp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let (server, base) = start(&tmp, &[]);
    http(
        "PUT",
        &format!("{base}/tags"),
        r#"{"tag":"exact","codec":"lossless"}"#,
    );
    http(
        "PUT",
        &format!("{base}/tags"),
        r#"{"tag":"door","codec":"swinging_door","dev":0.5,"step":0.1}"#,
    );
    write(&base, 0..1000);
    stop(server); // seals: the answers read archive files and unsealed points
    let (server, base) = start(&tmp, &[]);
    write(&base, 1000..1200);

    // The handshake: the server takes the client's version, and acknowledges the notification.
    let init = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": VERSION, "capabilities": {},
        "clientInfo": {"name": "test", "version": "1"}}});
    let (status, answer) = post(&base, None, &[], init);
    assert_eq!(status, 200, "{answer}");
    let info = &answer["result"];
    assert_eq!(info["protocolVersion"], VERSION);
    assert_eq!(info["serverInfo"]["name"], "vajradb");
    assert!(info["capabilities"]["tools"].is_object());
    assert!(
        info["instructions"]
            .as_str()
            .unwrap()
            .contains("milliseconds")
    );
    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let (status, _) = post(&base, None, &[("MCP-Protocol-Version", VERSION)], note);
    assert_eq!(status, 202);
    assert_eq!(rpc(&base, None, "ping", json!({})), json!({}));

    // Without tokens every tool is offered; the queries read-only, each description naming
    // the unit.
    let tools = rpc(&base, None, "tools/list", json!({}));
    let tools = tools["tools"].as_array().unwrap();
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "purge",
            "delete_tag",
            "define_tag",
            "write_readings",
            "tags",
            "browse",
            "find_tags",
            "describe_tag",
            "suggest_bound",
            "server",
            "snapshot",
            "recorded",
            "interpolated",
            "plot",
            "time_weighted",
            "stats",
            "wide",
            "sql"
        ]
    );
    for t in &tools[..4] {
        assert_eq!(t["annotations"]["readOnlyHint"], false, "{t}");
        assert_eq!(t["annotations"]["destructiveHint"], true, "{t}");
        let idempotent = t["name"] != "delete_tag";
        assert_eq!(t["annotations"]["idempotentHint"], idempotent, "{t}");
    }
    assert!(
        tools[3]["description"]
            .as_str()
            .unwrap()
            .contains("milliseconds")
    );
    for t in &tools[4..] {
        assert_eq!(t["annotations"]["readOnlyHint"], true, "{t}");
        assert_eq!(t["inputSchema"]["type"], "object", "{t}");
        assert!(
            t["description"].as_str().unwrap().contains("milliseconds"),
            "{t}"
        );
    }

    let tags = call(&base, "tags", json!({}));
    assert_eq!(tags["unit"], "ms");
    assert_eq!(tags["tags"], get(&base, "/tags"));

    // How the server runs, as GET /server answers it, with no path in it.
    let running = call(&base, "server", json!({}));
    assert_eq!(running, get(&base, "/server"));
    assert_eq!(running["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(running["unit"], "ms");
    assert_eq!(running["seal_every"], 100000);
    assert_eq!(running["format"], "vortex");
    assert_eq!(running["max_ahead"], 600);
    assert_eq!(running["flight"], Value::Null);
    assert_eq!(running["tls"], false);
    assert_eq!(running["tokens"], false);
    assert_eq!(running["last_seal"], Value::Null); // none since this start
    assert_eq!(running["data_files"], 1); // the seal on the way out
    assert_eq!(running["late_files"], 0);
    assert_eq!(running["summary_files"], 1);
    assert!(running["bytes"].as_u64().unwrap() > 1000, "{running}");
    assert!(!running.to_string().contains(tmp.to_str().unwrap()));
    assert!(fails(&base, "server", json!({"verbose": true})).contains("arguments"));

    // The 2026-07-28 revision: no handshake, each request carries its version.
    let meta = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}});
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "tags", "arguments": {}, "_meta": meta}});
    let headers = [
        ("MCP-Protocol-Version", "2026-07-28"),
        ("Mcp-Method", "tools/call"),
        ("Mcp-Name", "tags"),
    ];
    let (status, answer) = post(&base, None, &headers, body);
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["result"]["structuredContent"], tags);

    let snap = call(
        &base,
        "snapshot",
        json!({"tags": ["door", "exact", "none"]}),
    );
    for (i, tag) in ["door", "exact"].into_iter().enumerate() {
        let mut want = get(&base, &format!("/snapshot?tag={tag}"));
        want["tag"] = tag.into();
        assert_eq!(snap["values"][i], want);
    }
    assert_eq!(snap["missing"], json!(["none"]));

    for tag in ["exact", "door"] {
        // Recorded, in pages of 100, is the whole answer.
        let want = nulled(get(
            &base,
            &format!("/recorded?tag={tag}&start=10&end=1150"),
        ));
        let (mut got, mut start) = (vec![], json!(10));
        loop {
            let page = call(
                &base,
                "recorded",
                json!({"tag": tag, "start": start, "end": 1150, "limit": 100}),
            );
            let points = page["points"].as_array().unwrap();
            assert!(points.len() <= 100);
            got.extend(points.iter().cloned());
            if page["next"].is_null() {
                break;
            }
            start = page["next"].clone();
        }
        assert_eq!(Value::Array(got), want, "{tag}");

        // Interpolated, in pages of 7.
        let want = get(
            &base,
            &format!("/interpolated?tag={tag}&start=3&end=1190&interval=25"),
        );
        let (mut got, mut start) = (vec![], json!(3));
        loop {
            let page = call(
                &base,
                "interpolated",
                json!({"tag": tag, "start": start, "end": 1190, "interval": 25, "limit": 7}),
            );
            got.extend(page["points"].as_array().unwrap().iter().cloned());
            if page["next"].is_null() {
                break;
            }
            start = page["next"].clone();
        }
        assert_eq!(Value::Array(got), want, "{tag}");

        let plot = call(
            &base,
            "plot",
            json!({"tag": tag, "start": 0, "end": 1199, "intervals": 20}),
        );
        let want = nulled(get(
            &base,
            &format!("/plot?tag={tag}&start=0&end=1199&intervals=20"),
        ));
        assert_eq!(plot["points"], want);
        // By width, as /plot: 1200 / 70 rounds up to 18 intervals.
        let plot = call(
            &base,
            "plot",
            json!({"tag": tag, "start": 0, "end": 1199, "interval": 70}),
        );
        let want = nulled(get(
            &base,
            &format!("/plot?tag={tag}&start=0&end=1199&interval=70"),
        ));
        assert_eq!(plot["points"], want);

        let tw = call(
            &base,
            "time_weighted",
            json!({"tag": tag, "start": 0, "end": 1199}),
        );
        assert_eq!(
            tw,
            get(&base, &format!("/time-weighted?tag={tag}&start=0&end=1199"))
        );
        // Over the whole range, and per interval.
        let whole = call(&base, "stats", json!({"tag": tag, "start": 0, "end": 1199}));
        let want = get(&base, &format!("/stats?tag={tag}&start=0&end=1199"));
        assert_eq!(whole["rows"], want);
        let hourly = call(
            &base,
            "stats",
            json!({"tag": tag, "start": 0, "end": 1199, "interval": 100}),
        );
        let want = get(
            &base,
            &format!("/stats?tag={tag}&start=0&end=1199&interval=100"),
        );
        assert_eq!(hourly["rows"], want);
        assert_eq!(want.as_array().unwrap().len(), 12);
    }

    // Every tag on one grid, as HTTP's /wide, in pages.
    let tags = ["exact", "door"];
    let mut q: String = tags.iter().map(|t| format!("tag={t}&")).collect();
    q += "start=0&end=1199&interval=10";
    let want = get(&base, &format!("/wide?{q}"));
    let mut rows = vec![];
    let mut start = json!(0);
    while !start.is_null() {
        let page = call(
            &base,
            "wide",
            json!({"tags": tags, "start": start, "end": 1199, "interval": 10, "limit": 50}),
        );
        rows.extend(page["rows"].as_array().unwrap().iter().cloned());
        start = page["next"].clone();
    }
    assert_eq!(json!(rows), want);
    assert_eq!(rows.len(), 120);

    // A lossless tag's suggested bound, from its Good readings, as the library suggests it;
    // a lossy tag refused.
    let recorded = get(&base, "/recorded?tag=exact&start=0&end=1199");
    let good: Vec<(i64, f64)> = (recorded.as_array().unwrap().iter())
        .filter(|p| p["q"].as_u64().unwrap() < 0x8000_0000)
        .map(|p| (p["t"].as_i64().unwrap(), p["v"].as_f64().unwrap()))
        .collect();
    let floor = vajradb::codec::noise(&good);
    let dev = vajradb::codec::suggest_dev(floor);
    assert!(dev > 0.0);
    let mut suggested = call(&base, "suggest_bound", json!({"tag": "exact"}));
    assert!(
        (suggested["noise"].as_f64().unwrap() - floor).abs() < 1e-12,
        "{suggested}"
    );
    suggested.as_object_mut().unwrap().remove("noise");
    assert_eq!(
        suggested,
        json!({"readings": 1150, "codec": "swinging_door", "dev": dev,
               "step": vajradb::codec::default_step(dev)})
    );
    let part = call(
        &base,
        "suggest_bound",
        json!({"tag": "exact", "start": 500, "end": "1970-01-01T00:00:00.599Z"}),
    );
    assert_eq!(part["readings"], 100, "{part}");
    let refused = fails(&base, "suggest_bound", json!({"tag": "door"}));
    assert!(refused.contains("swinging_door"), "{refused}");
    assert!(fails(&base, "suggest_bound", json!({"tag": "nope"})).contains("no tag"));

    // Times as RFC 3339 timestamps, a start finer than the unit rounding up.
    let by_number = call(
        &base,
        "recorded",
        json!({"tag": "exact", "start": 101, "end": 200}),
    );
    let by_time = call(
        &base,
        "recorded",
        json!({"tag": "exact", "start": "1970-01-01T00:00:00.1005Z", "end": "1970-01-01T00:00:00.200Z"}),
    );
    assert_eq!(by_time, by_number);
    assert_eq!(by_number["points"].as_array().unwrap().len(), 100);
    // The default limit.
    let all = call(
        &base,
        "recorded",
        json!({"tag": "exact", "start": 0, "end": 1199}),
    );
    assert_eq!(all["points"].as_array().unwrap().len(), 1000);
    assert_eq!(all["next"], 1000);

    // SQL, without --flight, read-only, in rows with a limit.
    let sql = call(
        &base,
        "sql",
        json!({"query": "SELECT count(*) AS n, sum(quality) AS q FROM recorded('exact', 0, 1199)"}),
    );
    assert_eq!(sql["rows"], json!([{"n": 1200, "q": 50 * 0x8000_0000u64}]));
    assert_eq!(sql["truncated"], false);
    let sql = call(
        &base,
        "sql",
        json!({"query": "SELECT tag, dev FROM tags ORDER BY tag", "limit": 1}),
    );
    assert_eq!(sql["rows"], json!([{"tag": "door", "dev": 0.5}]));
    assert_eq!(sql["truncated"], true);
    assert!(fails(&base, "sql", json!({"query": "DROP TABLE tags"})).contains("not supported"));

    // Mistakes come back as tool errors an agent can read; an unknown tool is a protocol error.
    assert!(
        fails(
            &base,
            "recorded",
            json!({"tag": "none", "start": 0, "end": 1})
        )
        .contains("no tag")
    );
    assert!(
        fails(
            &base,
            "recorded",
            json!({"tag": "exact", "start": 0, "end": 1, "limit": 0})
        )
        .contains("limit")
    );
    assert!(
        fails(
            &base,
            "recorded",
            json!({"tag": "exact", "start": "soon", "end": 1})
        )
        .contains("RFC 3339")
    );
    assert!(
        fails(&base, "plot", json!({"tag": "exact", "start": 0, "end": 1})).contains("intervals")
    );
    for args in [
        json!({"tag": "exact", "start": 0, "end": 1, "intervals": 1, "interval": 1}),
        json!({"tag": "exact", "start": 0, "end": 1, "interval": 0}),
        json!({"tag": "exact", "start": 0, "end": 100_000, "interval": 1}),
    ] {
        assert!(fails(&base, "plot", args).contains("interval"));
    }
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "write", "arguments": {}}});
    let (_, answer) = post(&base, None, &[("MCP-Protocol-Version", VERSION)], body);
    assert_eq!(answer["error"]["code"], -32602);

    // A browser's request is refused, and there is no event stream to GET.
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    let origin = [
        ("MCP-Protocol-Version", VERSION),
        ("Origin", "http://example.com"),
    ];
    assert_eq!(post(&base, None, &origin, body).0, 403);
    let get = agent().get(format!("{base}/mcp")).call().unwrap();
    assert_eq!(get.status().as_u16(), 405);

    // Tool calls are timed by tool and outcome.
    let metrics = http("GET", &format!("{base}/metrics"), "");
    for key in [
        r#"vajradb_mcp_tool_call_duration_seconds_count{tool="recorded",outcome="ok"} "#,
        r#"vajradb_mcp_tool_call_duration_seconds_count{tool="plot",outcome="error"} "#,
    ] {
        assert!(
            metrics
                .lines()
                .any(|l| l.starts_with(key) && !l.ends_with(" 0")),
            "{key}:\n{metrics}"
        );
    }

    stop(server);
    std::fs::remove_dir_all(&tmp).unwrap();
}

/// Sends a request; returns its status and body, whatever the status.
fn status(method: &str, url: &str, body: &str) -> (u16, String) {
    let a = agent();
    let mut answer = match method {
        "GET" => a.get(url).call(),
        _ => a
            .put(url)
            .header("Content-Type", "application/json")
            .send(body),
    }
    .unwrap();
    let text = answer.body_mut().read_to_string().unwrap();
    (answer.status().as_u16(), text)
}

#[test]
fn tags_have_metadata_and_browse_by_path() {
    let tmp = std::env::temp_dir().join(format!("vajradb-mcp-meta-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let (server, base) = start(&tmp, &[]);
    let put = |body: Value| status("PUT", &format!("{base}/tags"), &body.to_string());
    for tag in [
        "plant/area1/pump3/flow",
        "plant/area1/pump3/speed",
        "plant/area1/tank1/level",
        "plant/area1/state",
        "plant/area2/pump1/flow",
        "plant/power",
        "other",
    ] {
        assert_eq!(put(json!({"tag": tag, "codec": "lossless"})).0, 204);
    }
    // Metadata alone: the settings stay.
    let flow = json!({"tag": "plant/area1/pump3/flow", "description": "Pump 3 discharge flow",
        "unit": "m3/h", "labels": {"area": "1", "kind": "pump"}});
    assert_eq!(put(flow).0, 204);
    let r = put(json!({"tag": "plant/area1/pump3/flow", "codec": "pla", "dev": 0.5, "step": 0.1}));
    assert_eq!(r.0, 204, "{}", r.1);
    // Through MCP too; one field changes, the others stay.
    let r = call(
        &base,
        "define_tag",
        json!({"tag": "plant/area1/tank1/level", "description": "Tank 1 level", "unit": "m"}),
    );
    assert_eq!(r, json!({"defined": "plant/area1/tank1/level"}));
    call(
        &base,
        "define_tag",
        json!({"tag": "plant/area1/tank1/level", "labels": {"kind": "tank"}}),
    );
    // Refused: metadata for an unknown tag, settings without a codec, a line break.
    let (code, text) = put(json!({"tag": "nope", "unit": "m"}));
    assert_eq!(code, 404, "{text}");
    assert_eq!(put(json!({"tag": "other", "dev": 1.0})).0, 400);
    assert_eq!(
        put(json!({"tag": "other", "description": "a
b"}))
        .0,
        400
    );
    let e = fails(&base, "define_tag", json!({"tag": "nope", "unit": "m"}));
    assert!(e.contains("no tag"), "{e}");

    // GET /tags: settings, and the metadata that is set.
    let tags = get(&base, "/tags");
    let by = |name: &str| {
        tags.as_array()
            .unwrap()
            .iter()
            .find(|t| t["tag"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(
        by("plant/area1/pump3/flow"),
        json!({"tag": "plant/area1/pump3/flow", "codec": "pla", "dev": 0.5, "step": 0.1,
            "max_gap": 0, "description": "Pump 3 discharge flow", "unit": "m3/h",
            "labels": {"area": "1", "kind": "pump"}})
    );
    assert_eq!(
        by("plant/area1/tank1/level"),
        json!({"tag": "plant/area1/tank1/level", "codec": "lossless", "dev": 0.0, "step": 0.0,
            "max_gap": 0, "description": "Tank 1 level", "unit": "m", "labels": {"kind": "tank"}})
    );
    assert_eq!(
        by("other"),
        json!({"tag": "other", "codec": "lossless", "dev": 0.0, "step": 0.0, "max_gap": 0})
    );
    // MCP's `tags` gives the same.
    assert_eq!(call(&base, "tags", json!({}))["tags"], tags);

    // Browsing: paths with their tag counts, then the tags; the same over MCP.
    let root = get(&base, "/browse");
    assert_eq!(
        root,
        json!({"paths": [{"path": "plant", "tags": 6}], "tags": [by("other")], "truncated": false})
    );
    assert_eq!(call(&base, "browse", json!({})), root);
    let area1 = get(&base, "/browse?path=plant%2Farea1");
    assert_eq!(
        area1["paths"],
        json!([{"path": "plant/area1/pump3", "tags": 2}, {"path": "plant/area1/tank1", "tags": 1}])
    );
    assert_eq!(area1["tags"][0]["tag"], "plant/area1/state");
    assert_eq!(get(&base, "/browse?path=plant%2Farea1%2F"), area1);
    assert_eq!(call(&base, "browse", json!({"path": "plant/area1"})), area1);
    let leaf = get(&base, "/browse?path=plant%2Farea1%2Fpump3");
    assert_eq!(leaf["paths"], json!([]));
    assert_eq!(leaf["tags"].as_array().unwrap().len(), 2);
    let empty = get(&base, "/browse?path=nowhere");
    assert_eq!(empty, json!({"paths": [], "tags": [], "truncated": false}));
    // A limit counts paths, then tags.
    let one = get(&base, "/browse?path=plant%2Farea1&limit=2");
    assert_eq!(
        (
            one["paths"].as_array().unwrap().len(),
            one["tags"].as_array().unwrap().len()
        ),
        (2, 0)
    );
    assert_eq!(one["truncated"], true);
    assert_eq!(
        call(&base, "browse", json!({"path": "plant/area1", "limit": 2})),
        one
    );
    assert_eq!(status("GET", &format!("{base}/browse?limit=0"), "").0, 400);

    // Finding: by name, description, unit or label, ignoring case, under a path.
    let found = |args: Value| -> Vec<String> {
        let r = call(&base, "find_tags", args);
        let tags = r["tags"].as_array().unwrap();
        tags.iter()
            .map(|t| t["tag"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        found(json!({"text": "PUMP"})),
        [
            "plant/area1/pump3/flow",
            "plant/area1/pump3/speed",
            "plant/area2/pump1/flow"
        ]
    );
    assert_eq!(
        found(json!({"text": "discharge"})),
        ["plant/area1/pump3/flow"]
    );
    assert_eq!(found(json!({"text": "m3/h"})), ["plant/area1/pump3/flow"]);
    assert_eq!(found(json!({"text": "tank"})), ["plant/area1/tank1/level"]);
    assert_eq!(
        found(json!({"text": "flow", "path": "plant/area2"})),
        ["plant/area2/pump1/flow"]
    );
    assert_eq!(
        found(json!({"text": "", "path": "plant/area1/pump3/"})).len(),
        2
    );
    let r = call(&base, "find_tags", json!({"text": "plant", "limit": 2}));
    assert_eq!(
        (r["tags"].as_array().unwrap().len(), &r["truncated"]),
        (2, &json!(true))
    );
    assert!(fails(&base, "find_tags", json!({"text": "", "limit": 0})).contains("limit"));

    // GET /tags with a search answers as `find_tags`.
    for (query, args) in [
        ("search=PUMP", json!({"text": "PUMP"})),
        ("search=m3%2Fh", json!({"text": "m3/h"})),
        (
            "search=flow&path=plant%2Farea2",
            json!({"text": "flow", "path": "plant/area2"}),
        ),
        (
            "path=plant%2Farea1%2Fpump3%2F",
            json!({"text": "", "path": "plant/area1/pump3/"}),
        ),
        ("search=plant&limit=2", json!({"text": "plant", "limit": 2})),
        ("limit=3", json!({"text": "", "limit": 3})),
        ("search=nothing", json!({"text": "nothing"})),
    ] {
        let http = get(&base, &format!("/tags?{query}"));
        assert_eq!(http, call(&base, "find_tags", args), "{query}");
    }
    assert_eq!(get(&base, "/tags?search=plant&limit=2")["truncated"], true);
    assert_eq!(status("GET", &format!("{base}/tags?limit=0"), "").0, 400);
    assert_eq!(
        status("GET", &format!("{base}/tags?limit=10001"), "").0,
        400
    );

    // Describing: settings, metadata and the current value.
    http(
        "POST",
        &format!("{base}/points"),
        r#"[{"tag":"plant/area1/pump3/flow","t":5,"v":12.5}]"#,
    );
    let d = call(
        &base,
        "describe_tag",
        json!({"tag": "plant/area1/pump3/flow"}),
    );
    let mut want = by("plant/area1/pump3/flow");
    want["current"] = json!({"t": 5, "v": 12.5, "q": 0});
    want["stale"] = Value::Null; // no stale_after
    assert_eq!(d, want);
    assert_eq!(
        call(&base, "describe_tag", json!({"tag": "other"}))["current"],
        Value::Null
    );
    assert!(fails(&base, "describe_tag", json!({"tag": "nope"})).contains("no tag"));

    // Metadata survives a restart.
    stop(server);
    let (server, base) = start(&tmp, &[]);
    assert_eq!(get(&base, "/tags"), tags);
    stop(server);
    std::fs::remove_dir_all(&tmp).unwrap();
}

fn hex_sha256(s: &str) -> String {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, s.as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// A tool call with `token`: its result (which may be a tool error).
fn call_as(base: &str, token: &str, name: &str, arguments: Value) -> Value {
    rpc(
        base,
        Some(token),
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
}

/// A tool call with `token` refused as a protocol error: its message.
fn refused(base: &str, token: &str, name: &str, arguments: Value) -> String {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": arguments}});
    let (status, answer) = post(
        base,
        Some(token),
        &[("MCP-Protocol-Version", VERSION)],
        body,
    );
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["error"]["code"], -32602, "{answer}");
    answer["error"]["message"].as_str().unwrap().to_string()
}

fn names(tools: &Value) -> Vec<String> {
    let tools = tools["tools"].as_array().unwrap();
    tools
        .iter()
        .map(|t| t["name"].as_str().unwrap().into())
        .collect()
}

#[test]
fn mcp_tools_follow_the_token_role() {
    const READ: &str = "read-token-0123456789abcdef0123456789abcdef";
    const WRITE: &str = "write-token-0123456789abcdef0123456789abcdef";
    const ADMIN: &str = "admin-token-0123456789abcdef0123456789abcdef";
    const LIMITED: &str = "limited-token-0123456789abcdef0123456789abcdef";
    const PLANT_ADMIN: &str = "plant-admin-token-0123456789abcdef0123456789abcdef";
    let tmp = std::env::temp_dir().join(format!("vajradb-mcp-auth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let tokens = tmp.join("tokens");
    let lines = format!(
        "{} read\n{} write\n{} admin\n{} write:plant/\n{} admin:plant/\n",
        hex_sha256(READ),
        hex_sha256(WRITE),
        hex_sha256(ADMIN),
        hex_sha256(LIMITED),
        hex_sha256(PLANT_ADMIN)
    );
    std::fs::write(&tokens, lines).unwrap();
    let (server, base) = start(&tmp.join("data"), &["--tokens", tokens.to_str().unwrap()]);
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let v = [("MCP-Protocol-Version", VERSION)];
    assert_eq!(post(&base, None, &v, list.clone()).0, 401);
    assert_eq!(post(&base, Some("wrong"), &v, list.clone()).0, 401);

    // Each role sees the tools it may call, and is refused the ones above it.
    let read = names(&rpc(&base, Some(READ), "tools/list", json!({})));
    assert_eq!(read.len(), 14);
    for n in ["browse", "find_tags", "describe_tag", "suggest_bound"] {
        assert!(read.iter().any(|r| r == n), "{n}");
    }
    assert!(read.iter().any(|n| n == "server"));
    assert!(
        !read
            .iter()
            .any(|n| ["write_readings", "define_tag", "delete_tag", "purge"].contains(&&n[..]))
    );
    let write = names(&rpc(&base, Some(WRITE), "tools/list", json!({})));
    assert_eq!(write[0], "write_readings");
    assert_eq!(write.len(), 15);
    assert_eq!(
        names(&rpc(&base, Some(ADMIN), "tools/list", json!({})))[..4],
        ["purge", "delete_tag", "define_tag", "write_readings"]
    );
    let tag = json!({"tag": "flow", "codec": "swinging_door", "dev": 0.5, "step": 0.1});
    let readings = json!({"readings": [
        {"tag": "flow", "t": 10, "v": 1.5},
        {"tag": "flow", "t": "1970-01-01T00:00:00.020Z", "v": 2.5, "q": 0x4000_0000u32},
    ]});
    let message = refused(&base, READ, "write_readings", readings.clone());
    assert!(message.contains("needs the write role"), "{message}");
    assert!(refused(&base, WRITE, "define_tag", tag.clone()).contains("needs the admin role"));
    let flow = json!({"tag": "flow"});
    assert!(refused(&base, WRITE, "delete_tag", flow.clone()).contains("needs the admin role"));
    assert!(refused(&base, WRITE, "purge", json!({})).contains("needs the admin role"));
    let tags = call_as(&base, READ, "tags", json!({}));
    assert_eq!(tags["structuredContent"]["tags"], json!([]));

    // An admin token defines a tag, as PUT /tags would.
    let r = call_as(&base, ADMIN, "define_tag", tag);
    assert_eq!(r["structuredContent"], json!({"defined": "flow"}), "{r}");
    let r = call_as(
        &base,
        ADMIN,
        "define_tag",
        json!({"tag": "x", "codec": "pla", "dev": -1}),
    );
    assert_eq!(r["isError"], true, "{r}");
    assert!(r["content"][0]["text"].as_str().unwrap().contains("dev"));
    let tags = call_as(&base, READ, "tags", json!({}));
    assert_eq!(
        tags["structuredContent"]["tags"],
        json!([{"tag": "flow", "codec": "swinging_door", "dev": 0.5, "step": 0.1, "max_gap": 0}])
    );

    // A write token writes readings, durable before the answer, which /recorded returns.
    let r = call_as(&base, WRITE, "write_readings", readings);
    assert_eq!(r["structuredContent"], json!({"written": 2}), "{r}");
    let mut answer = agent()
        .get(format!("{base}/recorded?tag=flow&start=0&end=100"))
        .header("Authorization", format!("Bearer {READ}"))
        .call()
        .unwrap();
    let recorded: Value =
        serde_json::from_str(&answer.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(
        recorded,
        json!([{"t": 10, "v": 1.5, "q": 0}, {"t": 20, "v": 2.5, "q": 0x4000_0000u32}])
    );

    // One bad reading (an unknown tag, a time finer than the unit) rejects the whole batch.
    for bad in [
        json!({"tag": "none", "t": 30, "v": 3.0}),
        json!({"tag": "flow", "t": "1970-01-01T00:00:00.0305Z", "v": 3.0}),
    ] {
        let batch = json!({"readings": [{"tag": "flow", "t": 30, "v": 3.0}, bad]});
        let r = call_as(&base, ADMIN, "write_readings", batch);
        assert_eq!(r["isError"], true, "{r}");
        let text = r["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("nothing was written"), "{text}");
    }
    let snap = call_as(&base, READ, "snapshot", json!({"tags": ["flow"]}));
    assert_eq!(snap["structuredContent"]["values"][0]["t"], 20);

    // A token limited to tags starting with "plant/" is told so, and writes only those.
    let tools = rpc(&base, Some(LIMITED), "tools/list", json!({}));
    let write = &tools["tools"][0];
    assert_eq!(write["name"], "write_readings");
    assert!(
        write["description"]
            .as_str()
            .unwrap()
            .contains(r#"start with "plant/""#),
        "{write}"
    );
    let full = rpc(&base, Some(WRITE), "tools/list", json!({}));
    assert!(
        !full["tools"][0]["description"]
            .as_str()
            .unwrap()
            .contains("only write")
    );
    let r = call_as(
        &base,
        ADMIN,
        "define_tag",
        json!({"tag": "plant/x", "codec": "lossless"}),
    );
    assert_eq!(r["isError"], false, "{r}");
    let batch = json!({"readings": [{"tag": "plant/x", "t": 1, "v": 1.0}, {"tag": "flow", "t": 40, "v": 4.0}]});
    let r = call_as(&base, LIMITED, "write_readings", batch);
    assert_eq!(r["isError"], true, "{r}");
    let text = r["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("\"flow\"") && text.contains("nothing was written"),
        "{text}"
    );
    let snap = call_as(&base, READ, "snapshot", json!({"tags": ["plant/x"]}));
    assert_eq!(snap["structuredContent"]["missing"], json!(["plant/x"]));
    let one = json!({"readings": [{"tag": "plant/x", "t": 1, "v": 1.0}]});
    let r = call_as(&base, LIMITED, "write_readings", one);
    assert_eq!(r["structuredContent"], json!({"written": 1}), "{r}");
    // Reads are not limited.
    let r = call_as(
        &base,
        LIMITED,
        "recorded",
        json!({"tag": "flow", "start": 0, "end": 100}),
    );
    assert_eq!(r["isError"], false, "{r}");

    // An admin token deletes a tag, as DELETE /tags would; one limited to tags only those.
    let r = call_as(&base, PLANT_ADMIN, "delete_tag", flow.clone());
    assert_eq!(r["isError"], true, "{r}");
    let r = call_as(&base, ADMIN, "delete_tag", flow.clone());
    assert_eq!(r["structuredContent"], json!({"deleted": "flow"}), "{r}");
    let r = call_as(&base, ADMIN, "delete_tag", flow.clone());
    assert_eq!(r["isError"], true, "{r}");
    let tags = call_as(&base, READ, "tags", json!({}));
    assert_eq!(tags["structuredContent"]["tags"][0]["tag"], "plant/x");
    assert_eq!(
        tags["structuredContent"]["tags"].as_array().unwrap().len(),
        1
    );
    let snap = call_as(&base, READ, "snapshot", json!({"tags": ["flow"]}));
    assert_eq!(snap["structuredContent"]["missing"], json!(["flow"]));
    let range = json!({"tag": "flow", "start": 0, "end": 100});
    assert_eq!(call_as(&base, READ, "recorded", range)["isError"], true);
    let one = json!({"readings": [{"tag": "flow", "t": 50, "v": 1.0}]});
    assert_eq!(
        call_as(&base, ADMIN, "write_readings", one)["isError"],
        true
    );
    for table in ["tags", "snapshot"] {
        let q = json!({"query": format!("SELECT tag FROM {table} ORDER BY tag")});
        let r = call_as(&base, READ, "sql", q);
        assert_eq!(
            r["structuredContent"]["rows"],
            json!([{"tag": "plant/x"}]),
            "{r}"
        );
    }
    // An admin token purges the deleted tag's history, as POST /purge would; one limited to
    // tags may not, since a purge applies every tag's deletions.
    let r = call_as(&base, PLANT_ADMIN, "purge", json!({}));
    assert_eq!(r["isError"], true, "{r}");
    let r = call_as(&base, ADMIN, "purge", json!({}));
    let purged = &r["structuredContent"];
    assert_eq!(purged["tags"], json!(["flow"]), "{r}");
    assert!(purged["files"].as_u64().unwrap() >= 1, "{r}");
    let r = call_as(&base, ADMIN, "purge", json!({}));
    assert_eq!(
        r["structuredContent"],
        json!({"tags": [], "files": 0, "bytes": 0})
    );
    let r = call_as(&base, PLANT_ADMIN, "delete_tag", json!({"tag": "plant/x"}));
    assert_eq!(r["structuredContent"], json!({"deleted": "plant/x"}), "{r}");

    stop(server);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn server_counts_seals_and_files() {
    let tmp = std::env::temp_dir().join(format!("vajradb-mcp-server-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let (server, base) = start(&tmp, &["--seal-every", "1", "--format", "parquet"]);
    http(
        "PUT",
        &format!("{base}/tags"),
        r#"{"tag":"exact","codec":"lossless"}"#,
    );
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    http(
        "POST",
        &format!("{base}/points"),
        r#"[{"tag":"exact","t":10,"v":1},{"tag":"exact","t":20,"v":2}]"#,
    );
    let mut s = Value::Null;
    for _ in 0..100 {
        s = call(&base, "server", json!({}));
        if s["data_files"] == 1 && s["summary_files"] == 1 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(s["seal_every"], 1, "{s}");
    assert_eq!(s["format"], "parquet");
    assert_eq!(s["data_files"], 1, "{s}");
    assert_eq!(s["summary_files"], 1);
    assert!(s["last_seal"].as_i64().unwrap() >= before, "{s}");

    // A late reading goes to a late file, with its summary.
    http(
        "POST",
        &format!("{base}/points"),
        r#"[{"tag":"exact","t":5,"v":0.5}]"#,
    );
    for _ in 0..100 {
        s = call(&base, "server", json!({}));
        // The late file is listed before its summary is written: wait for both.
        if s["late_files"] == 1 && s["summary_files"] == 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(s["late_files"], 1, "{s}");
    assert_eq!(s["summary_files"], 2);
    stop(server);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn the_server_answers_with_one_worker_thread() {
    let tmp = std::env::temp_dir().join(format!("vajradb-threads-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let (server, base) = start(&tmp, &["--threads", "1"]);
    #[cfg(target_os = "linux")]
    {
        // Counted before any request, while no blocking thread runs: those take the workers'
        // name too. Linux cuts thread names to 15 bytes. A thread names itself once it runs,
        // so the worker may not have its name yet: wait for it.
        let workers = || {
            let tasks = std::fs::read_dir(format!("/proc/{}/task", server.id())).unwrap();
            tasks
                .filter(|t| {
                    let comm = t.as_ref().unwrap().path().join("comm");
                    std::fs::read_to_string(comm).is_ok_and(|c| c.starts_with("tokio-r"))
                })
                .count()
        };
        let mut count = workers();
        for _ in 0..50 {
            if count > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            count = workers();
        }
        assert_eq!(count, 1);
    }
    http(
        "PUT",
        &format!("{base}/tags"),
        r#"{"tag":"exact","codec":"lossless"}"#,
    );
    http(
        "PUT",
        &format!("{base}/tags"),
        r#"{"tag":"door","codec":"swinging_door","dev":0.5,"step":0.1}"#,
    );
    write(&base, 0..100);
    // HTTP, and the MCP tools that wait on the store's lock off the one worker.
    let recorded = get(&base, "/recorded?tag=exact&start=0&end=1000");
    assert_eq!(recorded.as_array().unwrap().len(), 100);
    let snap = call(&base, "snapshot", json!({"tags": ["exact"]}));
    assert_eq!(snap["values"][0]["t"], 99);
    let sql = "SELECT count(*) AS n FROM recorded('exact', 0, 1000)";
    let r = call(&base, "sql", json!({"query": sql}));
    assert_eq!(r["rows"], json!([{"n": 100}]));
    stop(server);
    let out = Command::new(env!("CARGO_BIN_EXE_vajradb-server"))
        .args(["--dir", tmp.to_str().unwrap(), "--threads", "0"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--threads"));
    std::fs::remove_dir_all(&tmp).unwrap();
}

/// Milliseconds since the Unix epoch, the server's unit here.
fn now_ms() -> i64 {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    d.unwrap().as_millis() as i64
}

/// The stale tags' names and last times, as `GET /tags?…` or `find_tags` lists them.
fn stale_of(found: &Value) -> Vec<(String, Value)> {
    (found["tags"].as_array().unwrap().iter())
        .map(|t| (t["tag"].as_str().unwrap().to_string(), t["last"].clone()))
        .collect()
}

/// `vajradb_stale_tags` in a scrape.
fn stale_metric(base: &str) -> f64 {
    let text = http("GET", &format!("{base}/metrics"), "");
    let line = text.lines().find(|l| l.starts_with("vajradb_stale_tags "));
    line.unwrap().split(' ').nth(1).unwrap().parse().unwrap()
}

#[test]
fn tags_go_stale_and_fresh_again() {
    let tmp = std::env::temp_dir().join(format!("vajradb-mcp-stale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let (server, base) = start(&tmp, &[]);
    let put = |body: Value| status("PUT", &format!("{base}/tags"), &body.to_string());
    // a: expected every 3 s, so a write is fresh however slow the machine; b: no stale_after; c and other/d: expected, never written.
    let after = 3000;
    for (tag, stale_after) in [
        ("plant/a", Some(after)),
        ("plant/b", None),
        ("plant/c", Some(after)),
        ("other/d", Some(after)),
    ] {
        let r = put(json!({"tag": tag, "codec": "lossless"}));
        assert_eq!(r.0, 204, "{}", r.1);
        if let Some(a) = stale_after {
            // Metadata: settable alone, through MCP's define_tag too.
            call(&base, "define_tag", json!({"tag": tag, "stale_after": a}));
        }
    }
    let write = |tag: &str, t: i64| {
        let body = json!([{"tag": tag, "t": t, "v": 1.0}]);
        http("POST", &format!("{base}/points"), &body.to_string());
    };
    let t0 = now_ms();
    write("plant/a", t0);
    write("plant/b", t0);
    let null = Value::Null;
    let never = |tag: &str| (tag.to_string(), Value::Null);

    // Fresh: a was just written; c and d never were; b has no stale_after.
    let stale = get(&base, "/tags?stale=true");
    assert_eq!(stale_of(&stale), [never("other/d"), never("plant/c")]);
    assert_eq!(stale["truncated"], json!(false));
    let found = call(&base, "find_tags", json!({"text": "", "stale": true}));
    assert_eq!(found, stale);
    // Combined with path and search as without stale.
    let under = get(&base, "/tags?stale=true&path=plant&search=C");
    assert_eq!(stale_of(&under), [never("plant/c")]);
    // An age given: every tag, b among them, by that age.
    let aged = get(&base, "/tags?stale=true&stale_after=100000");
    assert_eq!(stale_of(&aged), [never("other/d"), never("plant/c")]);
    let a = call(&base, "describe_tag", json!({"tag": "plant/a"}));
    assert_eq!(
        (&a["stale_after"], &a["stale"]),
        (&json!(after), &json!(false))
    );
    let b = call(&base, "describe_tag", json!({"tag": "plant/b"}));
    assert_eq!((&b["stale_after"], &b["stale"]), (&null, &null));
    assert_eq!(stale_metric(&base), 2.0);

    // Time passes: a goes stale, with its last time; b only by an age shorter than its own.
    std::thread::sleep(std::time::Duration::from_millis(after as u64 + 200));
    let stale = get(&base, "/tags?stale=true");
    let a_last = ("plant/a".to_string(), json!(t0));
    assert_eq!(
        stale_of(&stale),
        [never("other/d"), a_last.clone(), never("plant/c")]
    );
    let aged = call(
        &base,
        "find_tags",
        json!({"text": "plant/", "stale": true, "stale_after": 100}),
    );
    let b_last = ("plant/b".to_string(), json!(t0));
    assert_eq!(stale_of(&aged), [a_last, b_last, never("plant/c")]);
    let a = call(&base, "describe_tag", json!({"tag": "plant/a"}));
    assert_eq!(a["stale"], json!(true));
    assert_eq!(stale_metric(&base), 3.0);

    // A reading comes: a is fresh again. One for d older than its stale_after keeps it stale.
    write("plant/a", now_ms());
    write("other/d", t0);
    let stale = get(&base, "/tags?stale=true");
    let d_last = ("other/d".to_string(), json!(t0));
    assert_eq!(stale_of(&stale), [d_last, never("plant/c")]);
    // stale_after 0 removes it: c is no longer expected, and GET /tags leaves it out.
    assert_eq!(put(json!({"tag": "plant/c", "stale_after": 0})).0, 204);
    assert_eq!(stale_metric(&base), 1.0);
    let tags = get(&base, "/tags");
    let c = (tags.as_array().unwrap().iter()).find(|t| t["tag"] == "plant/c");
    assert_eq!(c.unwrap()["stale_after"], null);
    assert!(c.unwrap().get("last").is_none());
    // A plain listing has no last times.
    let plain = get(&base, "/tags?path=plant");
    assert!(plain["tags"][0].get("last").is_none(), "{plain}");

    // Refused: an age without stale, a negative one, a negative setting.
    let tags_url = format!("{base}/tags");
    for q in ["?stale_after=10", "?stale=true&stale_after=-1"] {
        assert_eq!(status("GET", &format!("{tags_url}{q}"), "").0, 400, "{q}");
    }
    assert_eq!(put(json!({"tag": "plant/a", "stale_after": -1})).0, 400);
    let e = fails(&base, "find_tags", json!({"text": "", "stale_after": 10}));
    assert!(e.contains("stale=true"), "{e}");

    // Kept across a restart, current values too: d stale with its last time, c not expected.
    stop(server);
    let (server, base) = start(&tmp, &[]);
    let stale = stale_of(&get(&base, "/tags?stale=true"));
    assert_eq!(stale[0], ("other/d".to_string(), json!(t0)));
    assert!(stale.iter().all(|t| t.0 != "plant/c"), "{stale:?}");
    stop(server);
    std::fs::remove_dir_all(&tmp).unwrap();
}
