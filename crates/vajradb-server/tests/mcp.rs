//! Starts the server binary (without Flight SQL), writes points over HTTP, and drives `/mcp`
//! as an MCP client would: initialize, the initialized notification, tools/list, and every
//! tool through tools/call, comparing the answers with the HTTP API's; pages through recorded
//! and interpolated values; and checks that with tokens a call needs a valid one.
#![cfg(unix)]

use std::io::{BufRead, BufReader};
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
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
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

    // The tools, read-only, each description naming the unit.
    let tools = rpc(&base, None, "tools/list", json!({}));
    let tools = tools["tools"].as_array().unwrap();
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "tags",
            "snapshot",
            "recorded",
            "interpolated",
            "plot",
            "time_weighted",
            "sql"
        ]
    );
    for t in tools {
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

        let tw = call(
            &base,
            "time_weighted",
            json!({"tag": tag, "start": 0, "end": 1199}),
        );
        assert_eq!(
            tw,
            get(&base, &format!("/time-weighted?tag={tag}&start=0&end=1199"))
        );
    }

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

    stop(server);
    std::fs::remove_dir_all(&tmp).unwrap();
}

fn hex_sha256(s: &str) -> String {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, s.as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn mcp_needs_a_read_token() {
    const READ: &str = "read-token-0123456789abcdef0123456789abcdef";
    let tmp = std::env::temp_dir().join(format!("vajradb-mcp-auth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let tokens = tmp.join("tokens");
    std::fs::write(&tokens, format!("{} read\n", hex_sha256(READ))).unwrap();
    let (server, base) = start(&tmp.join("data"), &["--tokens", tokens.to_str().unwrap()]);
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let v = [("MCP-Protocol-Version", VERSION)];
    assert_eq!(post(&base, None, &v, list.clone()).0, 401);
    assert_eq!(post(&base, Some("wrong"), &v, list.clone()).0, 401);
    let tools = rpc(&base, Some(READ), "tools/list", json!({}));
    assert_eq!(tools["tools"].as_array().unwrap().len(), 7);
    let tags = rpc(
        &base,
        Some(READ),
        "tools/call",
        json!({"name": "tags", "arguments": {}}),
    );
    assert_eq!(tags["structuredContent"], json!({"unit": "ms", "tags": []}));
    stop(server);
    std::fs::remove_dir_all(&tmp).unwrap();
}
