//! Runs the server through the library, in this process, with one extra route and one
//! middleware, and checks they answer and see the caller's role, without tokens and with them.

use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use axum::{Extension, Router};
use vajradb_server::{Config, Role, Server};

const READ: &str = "read-token-0123456789abcdef0123456789abcdef";

fn hex_sha256(s: &str) -> String {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, s.as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The caller's role, or "none" without tokens.
fn name(role: Option<Extension<Role>>) -> String {
    role.map_or("none".into(), |Extension(r)| r.to_string())
}

/// Middleware: puts the caller's role in an `x-role` header of every answer.
async fn tag_role(request: Request, next: Next) -> Response {
    let role = name(request.extensions().get::<Role>().copied().map(Extension));
    let mut answer = next.run(request).await;
    answer.headers_mut().insert("x-role", role.parse().unwrap());
    answer
}

fn extend(r: Router) -> Router {
    r.route(
        "/hello",
        get(|role: Option<Extension<Role>>| async move { format!("hello, {}", name(role)) }),
    )
    .layer(middleware::from_fn(tag_role))
}

/// Opens a server on `dir` (port chosen by the system), adds [`extend`], serves it on a
/// thread of its own and returns its base URL. It ends with the test process.
fn start(dir: &std::path::Path, tokens: Option<std::path::PathBuf>) -> String {
    let config = Config {
        dir: dir.into(),
        listen: "127.0.0.1:0".into(),
        tokens,
        ..Config::default()
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime
        .block_on(Server::open(config))
        .unwrap()
        .with_router(extend);
    let base = format!("http://{}", server.addr());
    std::thread::spawn(move || runtime.block_on(server.serve()).unwrap());
    base
}

/// The status, `x-role` header and body of `GET path` with `token` (if any).
fn get_(base: &str, path: &str, token: Option<&str>) -> (u16, Option<String>, String) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let mut r = agent.get(format!("{base}{path}"));
    if let Some(t) = token {
        r = r.header("Authorization", format!("Bearer {t}"));
    }
    let mut answer = r.call().unwrap();
    let role = (answer.headers().get("x-role")).map(|v| v.to_str().unwrap().to_string());
    let body = answer.body_mut().read_to_string().unwrap();
    (answer.status().as_u16(), role, body)
}

#[test]
fn extra_route_and_middleware() {
    let tmp = std::env::temp_dir().join(format!("vajradb-library-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // Without tokens: no role on the request.
    let open = start(&tmp.join("open"), None);
    let (status, role, body) = get_(&open, "/hello", None);
    assert_eq!(
        (status, role.as_deref(), body.as_str()),
        (200, Some("none"), "hello, none")
    );
    // The middleware wraps the server's own routes too, which still answer.
    let (status, role, body) = get_(&open, "/tags", None);
    assert_eq!(
        (status, role.as_deref(), body.as_str()),
        (200, Some("none"), "[]")
    );

    // With tokens: the token check is in front of the extra route and the middleware.
    std::fs::write(tmp.join("tokens"), format!("{} read\n", hex_sha256(READ))).unwrap();
    let guarded = start(&tmp.join("guarded"), Some(tmp.join("tokens")));
    let (status, role, _) = get_(&guarded, "/hello", None);
    assert_eq!((status, role), (401, None));
    let (status, role, _) = get_(&guarded, "/hello", Some("wrong"));
    assert_eq!((status, role), (401, None));
    let (status, role, body) = get_(&guarded, "/hello", Some(READ));
    assert_eq!(
        (status, role.as_deref(), body.as_str()),
        (200, Some("read"), "hello, read")
    );
    let (status, role, _) = get_(&guarded, "/tags", Some(READ));
    assert_eq!((status, role.as_deref()), (200, Some("read")));

    let _ = std::fs::remove_dir_all(&tmp);
}

/// `GET /server` counts only the archive's own files, not another tool's beside them.
#[test]
fn server_counts_only_its_files() {
    let tmp = std::env::temp_dir().join(format!("vajradb-library-count-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let archive = tmp.join("archive");
    std::fs::create_dir_all(archive.join("export.parquet")).unwrap();
    for f in [
        "notes.vortex",
        "0123.late.parquet",
        "x.summary.vortex",
        "export.parquet/a",
    ] {
        std::fs::write(archive.join(f), "not VajraDB's").unwrap();
    }
    let base = start(&tmp, None);
    let (status, _, body) = get_(&base, "/server", None);
    assert_eq!(status, 200);
    let server: serde_json::Value = serde_json::from_str(&body).unwrap();
    for count in ["data_files", "late_files", "summary_files"] {
        assert_eq!(server[count], 0, "{count} in {body}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The status of `GET path` sent to `base` with `host` as its `Host` header.
fn status_with_host(base: &str, path: &str, host: &str) -> u16 {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(base.trim_start_matches("http://")).unwrap();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut answer = String::new();
    s.read_to_string(&mut answer).unwrap();
    answer[9..12].parse().unwrap()
}

#[test]
fn a_loopback_server_answers_only_loopback_hosts() {
    let tmp = std::env::temp_dir().join(format!("vajradb-host-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let base = start(&tmp, None);
    let port = base.rsplit(':').next().unwrap();
    for host in [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        "[::1]".into(),
    ] {
        assert_eq!(status_with_host(&base, "/tags", &host), 200, "{host}");
    }
    // A page, its data and the extra routes alike.
    for path in ["/tags", "/", "/hello"] {
        assert_eq!(
            status_with_host(&base, path, &format!("rebound.example:{port}")),
            403
        );
    }
    std::fs::remove_dir_all(&tmp).unwrap();
}
