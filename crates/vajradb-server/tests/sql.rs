//! Starts the server binary with Flight SQL on, writes points over HTTP, and checks that SQL
//! through a Flight SQL client gives exactly what the HTTP API gives; that only queries run;
//! and that with tokens and TLS a call needs a valid token.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use arrow_flight::sql::client::FlightSqlServiceClient;
use datafusion::arrow::array::{Array, AsArray, RecordBatch};
use datafusion::arrow::datatypes::{Float64Type, Int64Type};
use futures::TryStreamExt;
use serde_json::Value;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};

/// Starts the server with `args`; returns it, its HTTP address and its Flight SQL address.
fn start(dir: &Path, args: &[&str]) -> (Child, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_vajradb-server"))
        .args(["--dir", dir.to_str().unwrap(), "--listen", "127.0.0.1:0"])
        .args(["--flight", "127.0.0.1:0", "--seal-every", "100000"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = || {
        let mut l = String::new();
        out.read_line(&mut l).unwrap();
        l.trim().to_string()
    };
    let flight = line();
    let http = line();
    let flight = flight.strip_prefix("flight sql listening on ").unwrap();
    let http = http.strip_prefix("listening on ").unwrap();
    (child, http.to_string(), flight.to_string())
}

/// Stops the server (which seals) and returns what it logged.
fn stop(mut child: Child) -> String {
    let pid = child.id().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(child.wait().unwrap().success());
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    err
}

fn http(method: &str, url: &str, body: &str) -> String {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let mut answer = match method {
        "GET" => agent.get(url).call(),
        "PUT" => agent
            .put(url)
            .header("Content-Type", "application/json")
            .send(body),
        _ => agent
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

async fn client(channel: Channel, token: Option<&str>) -> FlightSqlServiceClient<Channel> {
    let mut c = FlightSqlServiceClient::new(channel);
    if let Some(t) = token {
        c.set_token(t.to_string());
    }
    c
}

/// Runs `query`, as a statement or a prepared statement.
async fn sql(
    c: &mut FlightSqlServiceClient<Channel>,
    query: &str,
    prepared: bool,
) -> Result<Vec<RecordBatch>, String> {
    let info = if prepared {
        let mut p = c
            .prepare(query.to_string(), None)
            .await
            .map_err(|e| e.to_string())?;
        p.execute().await
    } else {
        c.execute(query.to_string(), None).await
    }
    .map_err(|e| e.to_string())?;
    let mut batches = vec![];
    for endpoint in info.endpoint {
        let stream = c
            .do_get(endpoint.ticket.unwrap())
            .await
            .map_err(|e| e.to_string())?;
        batches.extend(
            stream
                .try_collect::<Vec<_>>()
                .await
                .map_err(|e| e.to_string())?,
        );
    }
    Ok(batches)
}

/// `(t, value, quality)` rows, as `GET /interpolated` gives them.
type Row = (i64, Option<f64>, Option<i64>);

fn rows(batches: &[RecordBatch]) -> Vec<Row> {
    let mut out = vec![];
    for b in batches {
        let t = b.column(0).as_primitive::<Int64Type>();
        let v = b.column(1).as_primitive::<Float64Type>();
        let q = b.column(2).as_primitive::<Int64Type>();
        for i in 0..b.num_rows() {
            let get = |a: &dyn Array| a.is_valid(i);
            out.push((
                t.value(i),
                get(v).then(|| v.value(i)),
                get(q).then(|| q.value(i)),
            ));
        }
    }
    out
}

fn json_rows(text: &str) -> Vec<Row> {
    let v: Vec<Value> = serde_json::from_str(text).unwrap();
    v.iter()
        .map(|p| (p["t"].as_i64().unwrap(), p["v"].as_f64(), p["q"].as_i64()))
        .collect()
}

#[test]
fn sql_answers_as_the_http_api() {
    let tmp = std::env::temp_dir().join(format!("vajradb-sql-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let (server, base, _) = start(&tmp, &[]);
    let base = format!("http://{base}");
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
    let (server, base, flight) = start(&tmp, &[]);
    let base = format!("http://{base}");
    write(&base, 1000..1100);

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let channel = Endpoint::from_shared(format!("http://{flight}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut c = client(channel, None).await;
        for tag in ["exact", "door"] {
            let want = json_rows(&http(
                "GET",
                &format!("{base}/interpolated?tag={tag}&start=-20&end=1120&interval=7"),
                "",
            ));
            assert!(
                want.iter()
                    .any(|r| r.1.is_none() && r.2 == Some(0x8000_0000))
            );
            assert!(
                want.iter().any(|r| r.2.is_none()),
                "outside the stored points"
            );
            for prepared in [false, true] {
                let q = format!(
                    "SELECT t, value, quality FROM interpolated('{tag}', -20, 1120, 7) ORDER BY t"
                );
                let got = rows(&sql(&mut c, &q, prepared).await.unwrap());
                assert_eq!(got, want, "{tag}, prepared: {prepared}");
            }

            let recorded = json_rows(&http(
                "GET",
                &format!("{base}/recorded?tag={tag}&start=0&end=1100"),
                "",
            ));
            let q = format!("SELECT * FROM recorded('{tag}', 0, 1100) ORDER BY t");
            let got = rows(&sql(&mut c, &q, false).await.unwrap());
            assert_eq!(got.len(), recorded.len());
            for (g, w) in got.iter().zip(&recorded) {
                // A Bad stored point's value is null in SQL, as stored (0) over HTTP.
                let bad = w.2.is_some_and(|q| q as u32 >= 0x8000_0000);
                assert_eq!((g.0, g.2), (w.0, w.2));
                assert_eq!(g.1, if bad { None } else { w.1 }, "{tag} at {}", g.0);
            }

            let tw: Value = serde_json::from_str(&http(
                "GET",
                &format!("{base}/time-weighted?tag={tag}&start=0&end=1100"),
                "",
            ))
            .unwrap();
            let q =
                format!("SELECT average, integral, duration FROM time_weighted('{tag}', 0, 1100)");
            let b = &sql(&mut c, &q, false).await.unwrap()[0];
            assert_eq!(
                b.column(0).as_primitive::<Float64Type>().value(0),
                tw["average"].as_f64().unwrap()
            );
            assert_eq!(
                b.column(2).as_primitive::<Int64Type>().value(0),
                tw["duration"].as_i64().unwrap()
            );
        }

        // Ordinary SQL on top: aggregates skip Bad values, joins line tags up by time.
        let b = &sql(
            &mut c,
            "SELECT count(value), count(*) FROM interpolated('exact', 0, 999, 1)",
            false,
        )
        .await
        .unwrap()[0];
        assert_eq!(b.column(0).as_primitive::<Int64Type>().value(0), 1000 - 50);
        assert_eq!(b.column(1).as_primitive::<Int64Type>().value(0), 1000);
        let b = &sql(
            &mut c,
            "SELECT max(abs(e.value - d.value)) FROM interpolated('exact', 0, 999, 1) e \
             JOIN interpolated('door', 0, 999, 1) d USING (t)",
            false,
        )
        .await
        .unwrap()[0];
        let worst = b.column(0).as_primitive::<Float64Type>().value(0);
        assert!(worst <= 0.5 + 1e-9, "the bound holds through SQL: {worst}");

        // The catalog and current values.
        let b = &sql(
            &mut c,
            "SELECT tag, codec, dev FROM tags ORDER BY tag",
            false,
        )
        .await
        .unwrap()[0];
        assert_eq!(b.column(0).as_string::<i32>().value(0), "door");
        assert_eq!(b.column(1).as_string::<i32>().value(0), "swinging_door");
        assert_eq!(b.column(2).as_primitive::<Float64Type>().value(0), 0.5);
        let b = &sql(
            &mut c,
            "SELECT t, value FROM snapshot WHERE tag = 'exact'",
            false,
        )
        .await
        .unwrap()[0];
        assert_eq!(b.column(0).as_primitive::<Int64Type>().value(0), 1099);
        assert_eq!(
            b.column(1).as_primitive::<Float64Type>().value(0),
            reading(1099)
        );

        // Only queries, and clear errors.
        for (refused, why) in [
            ("CREATE TABLE x (a INT)", "DDL not supported"),
            (
                "CREATE EXTERNAL TABLE x STORED AS CSV LOCATION '/etc/passwd'",
                "DDL not supported",
            ),
            (
                "INSERT INTO tags VALUES ('a', 'lossless', 0, 0, 0)",
                "DML not supported",
            ),
            (
                "SET datafusion.execution.batch_size = 1",
                "Statement not supported",
            ),
            ("SELECT * FROM interpolated('nope', 0, 10, 1)", "no tag"),
            (
                "SELECT * FROM interpolated('exact', 0, 10, 0)",
                "interval must be a positive",
            ),
            (
                "SELECT * FROM interpolated('exact', 0, 10)",
                "expected interpolated(tag, start, end, interval)",
            ),
        ] {
            let e = sql(&mut c, refused, false).await.unwrap_err();
            assert!(e.contains(why), "{refused}: {e}");
        }
    });
    stop(server);
    std::fs::remove_dir_all(&tmp).unwrap();
}

const READ: &str = "read-token-0123456789abcdef0123456789abcdef";

fn hex_sha256(s: &str) -> String {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, s.as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn flight_needs_a_token_and_tls_when_configured() {
    let tmp = std::env::temp_dir().join(format!("vajradb-sql-auth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let ca = cert.cert.pem();
    std::fs::write(tmp.join("cert.pem"), &ca).unwrap();
    std::fs::write(tmp.join("key.pem"), cert.signing_key.serialize_pem()).unwrap();
    std::fs::write(tmp.join("tokens"), format!("{} read\n", hex_sha256(READ))).unwrap();
    let p = |f: &str| tmp.join(f).to_str().unwrap().to_string();
    let (server, _, flight) = start(
        &tmp.join("data"),
        &[
            "--tokens",
            &p("tokens"),
            "--tls-cert",
            &p("cert.pem"),
            "--tls-key",
            &p("key.pem"),
        ],
    );
    let port = flight.rsplit(':').next().unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let tls = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(&ca))
            .domain_name("localhost");
        let channel = Endpoint::from_shared(format!("https://localhost:{port}"))
            .unwrap()
            .tls_config(tls)
            .unwrap()
            .connect()
            .await
            .unwrap();
        let query = "SELECT count(*) FROM tags";
        for token in [None, Some("nope"), Some(&READ[1..])] {
            let mut c = client(channel.clone(), token).await;
            let e = sql(&mut c, query, false).await.unwrap_err();
            assert!(e.contains("a valid token is needed"), "{e}");
        }
        let mut c = client(channel.clone(), Some(READ)).await;
        assert_eq!(sql(&mut c, query, false).await.unwrap()[0].num_rows(), 1);

        // A handshake with the token as password gives a bearer token to use from then on.
        let mut c = client(channel.clone(), None).await;
        assert!(c.handshake("me", "nope").await.is_err());
        c.handshake("me", READ).await.unwrap();
        assert_eq!(c.token().map(String::as_str), Some(READ));
        assert_eq!(sql(&mut c, query, true).await.unwrap()[0].num_rows(), 1);

        // Only TLS.
        let plain = Endpoint::from_shared(format!("http://localhost:{port}"))
            .unwrap()
            .connect()
            .await;
        if let Ok(plain) = plain {
            let mut c = client(plain, Some(READ)).await;
            assert!(sql(&mut c, query, false).await.is_err());
        }
    });
    stop(server);
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn flight_beyond_the_machine_without_tokens_warns() {
    let tmp = std::env::temp_dir().join(format!("vajradb-sql-warn-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let (server, _, _) = start(&tmp, &[]);
    assert!(!stop(server).contains("WARNING"));
    let (server, _, _) = start(&tmp, &["--flight", "0.0.0.0:0"]);
    assert!(stop(server).contains("Flight SQL on 0.0.0.0"));
    std::fs::remove_dir_all(&tmp).unwrap();
}
