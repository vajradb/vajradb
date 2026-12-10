//! Starts the server binary with Flight SQL on, writes points over HTTP, and checks that SQL
//! through a Flight SQL client gives exactly what the HTTP API gives; that only queries run;
//! and that with tokens and TLS a call needs a valid token.
#![cfg(unix)]

#[path = "../../../tests/first_lines.rs"]
mod first_lines;
use first_lines::first_lines;

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use arrow_flight::sql::client::FlightSqlServiceClient;
use datafusion::arrow::array::{Array, ArrayRef, AsArray, RecordBatch};
use datafusion::arrow::compute::cast;
use datafusion::arrow::datatypes::{DataType, Float64Type, Int64Type, TimeUnit};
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
    let [flight, http] = <[String; 2]>::try_from(first_lines(&mut child, 2)).unwrap();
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

/// A timestamp column as whole numbers in its unit.
fn whole(a: &ArrayRef) -> Vec<i64> {
    assert!(matches!(a.data_type(), DataType::Timestamp(_, Some(z)) if &**z == "UTC"));
    let a = cast(a, &DataType::Int64).unwrap();
    a.as_primitive::<Int64Type>().values().to_vec()
}

fn rows(batches: &[RecordBatch]) -> Vec<Row> {
    let mut out = vec![];
    for b in batches {
        let t = whole(b.column(0));
        let v = b.column(1).as_primitive::<Float64Type>();
        let q = b.column(2).as_primitive::<Int64Type>();
        for (i, &t) in t.iter().enumerate() {
            let get = |a: &dyn Array| a.is_valid(i);
            out.push((t, get(v).then(|| v.value(i)), get(q).then(|| q.value(i))));
        }
    }
    out
}

/// Each column of `batches` by name, as JSON values: null where null, times as whole numbers.
fn columns(batches: &[RecordBatch]) -> Vec<(String, Vec<Value>)> {
    let b = datafusion::arrow::compute::concat_batches(&batches[0].schema(), batches).unwrap();
    let schema = b.schema();
    let fields = schema.fields().iter();
    (fields.zip(b.columns()))
        .map(|(field, column)| {
            let values = match column.data_type() {
                DataType::Float64 => {
                    let a = column.as_primitive::<Float64Type>();
                    (0..a.len())
                        .map(|i| a.is_valid(i).then(|| a.value(i)).into())
                        .collect()
                }
                _ => {
                    let a = cast(column, &DataType::Int64).unwrap();
                    let a = a.as_primitive::<Int64Type>();
                    (0..a.len())
                        .map(|i| a.is_valid(i).then(|| a.value(i)).into())
                        .collect()
                }
            };
            (field.name().clone(), values)
        })
        .collect()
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
    // Metadata alone, on a tag that has settings.
    http(
        "PUT",
        &format!("{base}/tags"),
        r#"{"tag":"door","description":"Door position","unit":"%","labels":{"area":"1","kind":"door"}}"#,
    );
    write(&base, 0..1000);
    stop(server); // seals: the answers read archive files and unsealed points
    let (server, base, flight) = start(&tmp, &[]);
    let base = format!("http://{base}");
    write(&base, 1000..1100);
    let running: Value = serde_json::from_str(&http("GET", &format!("{base}/server"), "")).unwrap();
    assert_eq!(running["flight"], flight.as_str());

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

            // Plot by a count of intervals or by their width, as over HTTP.
            let plot = json_rows(&http(
                "GET",
                &format!("{base}/plot?tag={tag}&start=0&end=1099&intervals=11"),
                "",
            ));
            let by_width = http(
                "GET",
                &format!("{base}/plot?tag={tag}&start=0&end=1099&interval=100"),
                "",
            );
            assert_eq!(json_rows(&by_width), plot);
            for q in [
                format!("SELECT * FROM plot('{tag}', 0, 1099, 11) ORDER BY t"),
                format!(
                    "SELECT * FROM plot('{tag}', 0, 1099, interval '100 milliseconds') ORDER BY t"
                ),
            ] {
                let got = rows(&sql(&mut c, &q, false).await.unwrap());
                assert_eq!(got.len(), plot.len(), "{q}");
                for (g, w) in got.iter().zip(&plot) {
                    let bad = w.2.is_some_and(|q| q as u32 >= 0x8000_0000);
                    assert_eq!((g.0, g.2), (w.0, w.2));
                    assert_eq!(g.1, if bad { None } else { w.1 }, "{q} at {}", g.0);
                }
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

            // Statistics per interval and over the whole range, field by field.
            for (q, path) in [
                (
                    format!("SELECT * FROM stats('{tag}', 0, 1100, 100) ORDER BY t"),
                    format!("{base}/stats?tag={tag}&start=0&end=1100&interval=100"),
                ),
                (
                    format!("SELECT * FROM stats('{tag}', 0, 1100)"),
                    format!("{base}/stats?tag={tag}&start=0&end=1100"),
                ),
            ] {
                let want: Vec<Value> = serde_json::from_str(&http("GET", &path, "")).unwrap();
                let got = sql(&mut c, &q, false).await.unwrap();
                let got = columns(&got);
                assert_eq!(got[0].1.len(), want.len(), "{q}");
                for (name, got) in got {
                    let want: Vec<Value> = want.iter().map(|w| w[&name].clone()).collect();
                    assert_eq!(got, want, "{q}: {name}");
                }
            }

            // Both tags on one grid: the same columns as HTTP's /wide.
            let q = "SELECT * FROM wide(0, 1100, 50, 'exact', 'door') ORDER BY t";
            let path = format!("{base}/wide?tag=exact&tag=door&start=0&end=1100&interval=50");
            let want: Vec<Value> = serde_json::from_str(&http("GET", &path, "")).unwrap();
            let got = columns(&sql(&mut c, q, false).await.unwrap());
            let names: Vec<&str> = got.iter().map(|c| c.0.as_str()).collect();
            assert_eq!(names, ["t", "exact", "exact.q", "door", "door.q"]);
            assert_eq!(got[0].1.len(), want.len());
            for (name, got) in got {
                let want: Vec<Value> = want.iter().map(|w| w[&name].clone()).collect();
                assert_eq!(got, want, "{q}: {name}");
            }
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
        // Metadata: null where unset; labels a map.
        let b = &sql(
            &mut c,
            "SELECT tag, description, unit, labels FROM tags ORDER BY tag",
            false,
        )
        .await
        .unwrap()[0];
        let text = |i: usize| b.column(i).as_string::<i32>();
        assert_eq!(text(1).value(0), "Door position");
        assert_eq!(text(2).value(0), "%");
        assert_eq!(text(3).value(0), r#"{"area":"1","kind":"door"}"#);
        assert!(text(1).is_null(1) && text(2).is_null(1) && text(3).is_null(1));
        let b = &sql(
            &mut c,
            r#"SELECT tag FROM tags WHERE labels LIKE '%"area":"1"%' AND unit = '%'"#,
            true,
        )
        .await
        .unwrap()[0];
        assert_eq!(b.num_rows(), 1);
        let b = &sql(
            &mut c,
            "SELECT t, value FROM snapshot WHERE tag = 'exact'",
            false,
        )
        .await
        .unwrap()[0];
        assert_eq!(whole(b.column(0)), [1099]);
        assert_eq!(
            b.column(0).data_type(),
            &DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into()))
        );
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
                "INSERT INTO tags VALUES ('a', 'lossless', 0, 0, 0, NULL, NULL, NULL, NULL, NULL, NULL)",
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
            (
                "SELECT * FROM plot('exact', 0, 10, 0)",
                "intervals must be from 1 to 250000",
            ),
            (
                "SELECT * FROM plot('exact', 0, 1000000000, interval '1 millisecond')",
                "interval is too narrow",
            ),
            (
                "SELECT * FROM plot('exact', 0, 10, interval '1 microsecond')",
                "not a whole number of ms",
            ),
        ] {
            let e = sql(&mut c, refused, false).await.unwrap_err();
            assert!(e.contains(why), "{refused}: {e}");
        }
    });
    // Every call was timed, by method and gRPC status: OK, and 3 for a refused query.
    let metrics = http("GET", &format!("{base}/metrics"), "");
    for key in [
        r#"vajradb_flight_request_duration_seconds_count{method="GetFlightInfo",code="0"} "#,
        r#"vajradb_flight_request_duration_seconds_count{method="DoGet",code="0"} "#,
        r#"vajradb_flight_request_duration_seconds_count{method="GetFlightInfo",code="3"} "#,
    ] {
        let line = metrics.lines().find(|l| l.starts_with(key));
        let n: f64 = line.unwrap_or_else(|| panic!("{key}:\n{metrics}"))[key.len()..]
            .parse()
            .unwrap();
        assert!(n > 0.0, "{key}");
    }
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

/// 2026-01-01T00:00:00Z in nanoseconds.
const JAN_2026: i64 = 1_767_225_600_000_000_000;

#[test]
fn sql_takes_and_gives_timestamps_in_the_directorys_unit() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    for (unit, per, arrow) in [
        ("ms", 1_000_000, TimeUnit::Millisecond),
        ("ns", 1, TimeUnit::Nanosecond),
    ] {
        let tmp = std::env::temp_dir().join(format!("vajradb-sql-{unit}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (server, base, flight) = start(&tmp, &["--unit", unit]);
        let base = format!("http://{base}");
        http(
            "PUT",
            &format!("{base}/tags"),
            r#"{"tag":"x","codec":"lossless"}"#,
        );
        // One point a second from 2026-01-01 for ten minutes, and the last hour up to now.
        let second = 1_000_000_000 / per;
        let start = JAN_2026 / per;
        let recent = (now - 3_600_000) * (1_000_000 / per);
        let points: Vec<String> = (0..600)
            .map(|i| (start + i * second, i))
            .chain((0..3600).map(|i| (recent + i * second, i)))
            .map(|(t, i)| format!(r#"{{"tag":"x","t":{t},"v":{i}}}"#))
            .collect();
        http(
            "POST",
            &format!("{base}/points"),
            &format!("[{}]", points.join(",")),
        );

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let channel = Endpoint::from_shared(format!("http://{flight}"))
                .unwrap()
                .connect()
                .await
                .unwrap();
            let mut c = client(channel, None).await;
            let end = start + 60 * second;
            let want = json_rows(&http(
                "GET",
                &format!("{base}/interpolated?tag=x&start={start}&end={end}&interval={second}"),
                "",
            ));
            assert_eq!(want.len(), 61);
            // Timestamps (any unit, with a zone or without, as UTC), intervals, and the
            // integer form all give the HTTP answer.
            for args in [
                "TIMESTAMP '2026-01-01T00:00:00', TIMESTAMP '2026-01-01T00:01:00', \
                 interval '1 second'"
                    .to_string(),
                "to_timestamp_seconds(1767225600), \
                 TIMESTAMP '2026-01-01T01:01:00+01:00', interval '1000 milliseconds'"
                    .to_string(),
                format!("{start}, {end}, {second}"),
            ] {
                let q = format!("SELECT * FROM interpolated('x', {args}) ORDER BY t");
                let b = sql(&mut c, &q, false).await.unwrap();
                assert_eq!(
                    b[0].column(0).data_type(),
                    &DataType::Timestamp(arrow, Some("UTC".into())),
                    "{unit}"
                );
                assert_eq!(rows(&b), want, "{unit}: {args}");
            }
            let q = "SELECT count(*) FROM recorded('x', TIMESTAMP '2026-01-01T00:00:00', \
                     TIMESTAMP '2026-01-01T00:09:59') WHERE t >= TIMESTAMP '2026-01-01T00:05:00'";
            let b = &sql(&mut c, q, false).await.unwrap()[0];
            assert_eq!(b.column(0).as_primitive::<Int64Type>().value(0), 300);

            // Relative to now, and the snapshot's time as a timestamp.
            let q = "SELECT count(*) FROM recorded('x', \
                     date_trunc('second', now()) - interval '1 day', date_trunc('second', now())) \
                     WHERE t > now() - interval '30 minutes'";
            let b = &sql(&mut c, q, false).await.unwrap()[0];
            let n = b.column(0).as_primitive::<Int64Type>().value(0);
            assert!((1795..=1800).contains(&n), "{unit}: {n}");
            let q = "SELECT count(*) FROM snapshot WHERE t > now() - interval '1 minute'";
            let b = &sql(&mut c, q, false).await.unwrap()[0];
            assert_eq!(b.column(0).as_primitive::<Int64Type>().value(0), 1);

            // A range finer than the unit is rounded inwards: it keeps the same stored points.
            for (q, want) in [
                (
                    "SELECT count(*) FROM recorded('x', now() - interval '30 minutes', now())",
                    1795..=1800,
                ),
                (
                    "SELECT count(*) FROM recorded('x', TIMESTAMP '2026-01-01T00:00:00.0005', \
                     TIMESTAMP '2026-01-01T00:00:09.9995')",
                    9..=9,
                ),
            ] {
                let b = &sql(&mut c, q, false).await.unwrap()[0];
                let n = b.column(0).as_primitive::<Int64Type>().value(0);
                assert!(want.contains(&n), "{unit}: {q}: {n}");
            }

            // Refused: an interval the unit cannot hold exactly, a time out of its range, and
            // months.
            let mut refused = vec![(
                "SELECT * FROM recorded('x', to_timestamp_seconds(9000000000000000000), \
                 to_timestamp_seconds(9000000000000000001))",
                "out of range in",
            )];
            if unit == "ms" {
                refused.push((
                    "SELECT * FROM interpolated('x', 0, 10, interval '1 microsecond')",
                    "is not a whole number of ms",
                ));
            }
            refused.push((
                "SELECT * FROM interpolated('x', 0, 10, interval '1 month')",
                "expected interpolated(tag, start, end, interval): whole numbers or timestamps",
            ));
            for (q, why) in refused {
                let e = sql(&mut c, q, false).await.unwrap_err();
                assert!(e.contains(why), "{unit}: {q}: {e}");
            }
        });
        stop(server);
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}

#[test]
fn the_tags_table_says_which_tags_are_stale() {
    let tmp = std::env::temp_dir().join(format!("vajradb-sql-stale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let (server, base, flight) = start(&tmp, &[]);
    let base = format!("http://{base}");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    // fresh: within its hour; late: a reading 5 s ago, expected every second; none: unset.
    for body in [
        r#"{"tag":"fresh","codec":"lossless","stale_after":3600000}"#,
        r#"{"tag":"late","codec":"lossless","stale_after":1000}"#,
        r#"{"tag":"none","codec":"lossless"}"#,
    ] {
        http("PUT", &format!("{base}/tags"), body);
    }
    let points = format!(
        r#"[{{"tag":"fresh","t":{},"v":1}},{{"tag":"late","t":{},"v":1}}]"#,
        now - 1000,
        now - 5000
    );
    http("POST", &format!("{base}/points"), &points);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let channel = Endpoint::from_shared(format!("http://{flight}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut c = client(channel, None).await;
        let q = "SELECT tag, stale_after, last, stale FROM tags ORDER BY tag";
        let b = &sql(&mut c, q, false).await.unwrap()[0];
        let after = b.column(1).as_primitive::<Int64Type>();
        assert_eq!(
            (0..3)
                .map(|i| after.is_valid(i).then(|| after.value(i)))
                .collect::<Vec<_>>(),
            [Some(3_600_000), Some(1000), None]
        );
        assert_eq!(
            b.column(2).data_type(),
            &DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into()))
        );
        let last = cast(b.column(2), &DataType::Int64).unwrap();
        let last = last.as_primitive::<Int64Type>();
        assert_eq!(
            (0..3)
                .map(|i| last.is_valid(i).then(|| last.value(i)))
                .collect::<Vec<_>>(),
            [Some(now - 1000), Some(now - 5000), None]
        );
        let stale = b.column(3).as_boolean();
        assert_eq!(
            (0..3)
                .map(|i| stale.is_valid(i).then(|| stale.value(i)))
                .collect::<Vec<_>>(),
            [Some(false), Some(true), None]
        );
        // An age of the query's own: by `last`.
        let q = "SELECT tag FROM tags WHERE last IS NULL OR last < now() - interval '2 seconds' \
                 ORDER BY tag";
        let b = &sql(&mut c, q, false).await.unwrap()[0];
        let tags: Vec<_> = (b.column(0).as_string::<i32>().iter()).flatten().collect();
        assert_eq!(tags, ["late", "none"]);
    });
    stop(server);
    std::fs::remove_dir_all(&tmp).unwrap();
}
