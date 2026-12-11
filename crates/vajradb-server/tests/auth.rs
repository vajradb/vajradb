//! Starts the server binary with tokens and TLS (a certificate made in the test) and checks
//! that it refuses requests without a valid token (401) or with too low a role (403), accepts
//! the rest over HTTPS, and only over HTTPS; and that it warns when it listens beyond the
//! machine without authentication.
#![cfg(unix)]

#[path = "../../../tests/first_lines.rs"]
mod first_lines;
use first_lines::first_lines;

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use ureq::tls::{Certificate, RootCerts, TlsConfig};

const READ: &str = "read-token-0123456789abcdef0123456789abcdef";
const WRITE: &str = "write-token-0123456789abcdef0123456789abcdef";
const ADMIN: &str = "admin-token-0123456789abcdef0123456789abcdef";

fn hex_sha256(s: &str) -> String {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, s.as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Starts the server with `args`; returns it and the address it listens on.
fn start(dir: &Path, args: &[&str]) -> (Child, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_vajradb-server"))
        .args(["--dir", dir.to_str().unwrap()])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let line = first_lines(&mut child, 1).remove(0);
    let addr = line
        .trim()
        .strip_prefix("listening on ")
        .unwrap()
        .to_string();
    (child, addr)
}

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

fn agent(ca: Option<&str>) -> ureq::Agent {
    let mut tls = TlsConfig::builder();
    if let Some(ca) = ca {
        let cert = Certificate::from_pem(ca.as_bytes()).unwrap();
        tls = tls.root_certs(RootCerts::Specific(Arc::new(vec![cert])));
    }
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .tls_config(tls.build())
        .build()
        .into()
}

/// The status of `method path` with `token` (if any).
fn status(agent: &ureq::Agent, base: &str, method: &str, path: &str, token: Option<&str>) -> u16 {
    let url = format!("{base}{path}");
    let bearer = token.map(|t| format!("Bearer {t}"));
    let answer = match method {
        "GET" => {
            let mut r = agent.get(&url);
            if let Some(b) = &bearer {
                r = r.header("Authorization", b);
            }
            r.call()
        }
        _ => {
            let mut r = match method {
                "PUT" => agent.put(&url),
                _ => agent.post(&url),
            };
            if let Some(b) = &bearer {
                r = r.header("Authorization", b);
            }
            let body = match path {
                "/tags" => r#"{"tag": "a", "codec": "lossless"}"#,
                _ => r#"[{"tag": "a", "t": 1, "v": 2.5}]"#,
            };
            r.header("Content-Type", "application/json").send(body)
        }
    };
    answer.unwrap().status().as_u16()
}

#[test]
fn tokens_and_roles_over_https() {
    let tmp = std::env::temp_dir().join(format!("vajradb-auth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let cert =
        rcgen::generate_simple_self_signed(vec!["localhost".into(), "127.0.0.1".into()]).unwrap();
    let ca = cert.cert.pem();
    std::fs::write(tmp.join("cert.pem"), &ca).unwrap();
    std::fs::write(tmp.join("key.pem"), cert.signing_key.serialize_pem()).unwrap();
    let tokens = format!(
        "# hash role name\n{} read dashboards\n{} write mqtt connector\n{} admin ops\n",
        hex_sha256(READ),
        hex_sha256(WRITE),
        hex_sha256(ADMIN)
    );
    std::fs::write(tmp.join("tokens"), tokens).unwrap();
    let p = |f: &str| tmp.join(f).to_str().unwrap().to_string();
    let (server, addr) = start(
        &tmp.join("data"),
        &[
            "--listen",
            "127.0.0.1:0",
            "--tokens",
            &p("tokens"),
            "--tls-cert",
            &p("cert.pem"),
            "--tls-key",
            &p("key.pem"),
        ],
    );
    let base = format!("https://{addr}");
    let a = agent(Some(&ca));

    // No token, or a wrong one: 401, whatever the request.
    for (method, path) in [("GET", "/tags"), ("POST", "/points"), ("PUT", "/tags")] {
        assert_eq!(
            status(&a, &base, method, path, None),
            401,
            "{method} {path}"
        );
        assert_eq!(status(&a, &base, method, path, Some("nope")), 401);
        assert_eq!(status(&a, &base, method, path, Some(&READ[1..])), 401);
    }
    assert_eq!(
        status(&a, &base, "GET", "/recorded?tag=a&start=0&end=9", None),
        401
    );

    // Each role may do its own and the lower roles' requests, and nothing above: 403.
    assert_eq!(status(&a, &base, "PUT", "/tags", Some(READ)), 403);
    assert_eq!(status(&a, &base, "PUT", "/tags", Some(WRITE)), 403);
    assert_eq!(status(&a, &base, "PUT", "/tags", Some(ADMIN)), 204);
    assert_eq!(status(&a, &base, "POST", "/points", Some(READ)), 403);
    assert_eq!(status(&a, &base, "POST", "/points", Some(WRITE)), 204);
    assert_eq!(status(&a, &base, "POST", "/points", Some(ADMIN)), 204);
    for token in [READ, WRITE, ADMIN] {
        assert_eq!(status(&a, &base, "GET", "/tags", Some(token)), 200);
        assert_eq!(
            status(&a, &base, "GET", "/snapshot?tag=a", Some(token)),
            200
        );
    }
    let delete = |token: &str| {
        let r = a.delete(format!("{base}/tags?tag=a"));
        let r = r.header("Authorization", format!("Bearer {token}")).call();
        r.unwrap().status().as_u16()
    };
    assert_eq!(delete(READ), 403);
    assert_eq!(delete(WRITE), 403);
    assert_eq!(delete(ADMIN), 204);
    assert_eq!(delete(ADMIN), 404);
    assert_eq!(status(&a, &base, "POST", "/purge", Some(READ)), 403);
    assert_eq!(status(&a, &base, "POST", "/purge", Some(WRITE)), 403);
    assert_eq!(status(&a, &base, "POST", "/purge", Some(ADMIN)), 200);

    // How it runs: TLS and tokens on, and no path to the tokens, certificate or key.
    let mut answer = a
        .get(format!("{base}/server"))
        .header("Authorization", format!("Bearer {READ}"))
        .call()
        .unwrap();
    let text = answer.body_mut().read_to_string().unwrap();
    assert_eq!(answer.status().as_u16(), 200, "{text}");
    assert!(
        text.contains(r#""tls":true"#) && text.contains(r#""tokens":true"#),
        "{text}"
    );
    assert!(
        !text.contains(tmp.to_str().unwrap()) && !text.contains(".pem"),
        "{text}"
    );
    assert_eq!(status(&a, &base, "GET", "/server", None), 401);

    // Only HTTPS, and only to a client that trusts the certificate.
    assert!(agent(None).get(format!("{base}/tags")).call().is_err());
    let plain = agent(Some(&ca))
        .get(format!("http://{addr}/tags"))
        .header("Authorization", format!("Bearer {READ}"))
        .call();
    assert!(plain.is_err() || plain.unwrap().status().as_u16() >= 400);

    let log = stop(server);
    assert!(!log.contains("WARNING"), "{log}");
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn a_bad_tokens_file_stops_the_server() {
    let tmp = std::env::temp_dir().join(format!("vajradb-auth-bad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    for (name, text) in [("typo", "abc read\n"), ("empty", "# no tokens yet\n")] {
        std::fs::write(tmp.join(name), text).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_vajradb-server"))
            .args(["--dir", tmp.join("data").to_str().unwrap()])
            .args(["--listen", "127.0.0.1:0"])
            .args(["--tokens", tmp.join(name).to_str().unwrap()])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{name}");
        assert!(out.stdout.is_empty(), "{name}: it must not listen");
        assert!(String::from_utf8_lossy(&out.stderr).contains(name));
    }
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn listening_beyond_the_machine_without_tokens_warns() {
    let tmp = std::env::temp_dir().join(format!("vajradb-auth-warn-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let (server, _) = start(&tmp, &["--listen", "127.0.0.1:0"]);
    assert!(!stop(server).contains("WARNING"));
    let (server, _) = start(&tmp, &["--listen", "0.0.0.0:0"]);
    assert!(stop(server).contains("WITHOUT AUTHENTICATION"));
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn a_token_limited_to_tags_writes_only_those() {
    let tmp = std::env::temp_dir().join(format!("vajradb-auth-tags-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let tokens = format!(
        "{} admin ops\n{} write:plant/area1/ line 1\n{} admin:derived/ agent\n",
        hex_sha256(ADMIN),
        hex_sha256(WRITE),
        hex_sha256(READ)
    );
    std::fs::write(tmp.join("tokens"), tokens).unwrap();
    let (server, addr) = start(
        &tmp.join("data"),
        &[
            "--listen",
            "127.0.0.1:0",
            "--tokens",
            tmp.join("tokens").to_str().unwrap(),
        ],
    );
    let (base, a) = (format!("http://{addr}"), agent(None));
    let send = |method: &str, path: &str, token: &str, body: &str| {
        let url = format!("{base}{path}");
        let r = match method {
            "PUT" => a.put(&url),
            _ => a.post(&url),
        };
        let mut answer = r
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .send(body)
            .unwrap();
        let text = answer.body_mut().read_to_string().unwrap();
        (answer.status().as_u16(), text)
    };
    let get = |path: &str, token: &str| {
        a.get(format!("{base}{path}"))
            .header("Authorization", format!("Bearer {token}"))
            .call()
            .unwrap()
            .status()
            .as_u16()
    };
    let tag = |t: &str| format!(r#"{{"tag": "{t}", "codec": "lossless"}}"#);
    for t in ["plant/area1/TI-101", "plant/area2/TI-201", "derived/avg"] {
        assert_eq!(send("PUT", "/tags", ADMIN, &tag(t)).0, 204);
    }

    // A batch with one tag outside the prefix is refused whole.
    let (status, text) = send(
        "POST",
        "/points",
        WRITE,
        r#"[{"tag": "plant/area1/TI-101", "t": 1, "v": 1}, {"tag": "plant/area2/TI-201", "t": 1, "v": 2}]"#,
    );
    assert_eq!(status, 403, "{text}");
    assert!(text.contains("plant/area2/TI-201"), "{text}");
    assert_eq!(get("/snapshot?tag=plant%2Farea1%2FTI-101", WRITE), 404);
    let ok = r#"[{"tag": "plant/area1/TI-101", "t": 1, "v": 1}]"#;
    assert_eq!(send("POST", "/points", WRITE, ok).0, 204);
    assert_eq!(get("/snapshot?tag=plant%2Farea1%2FTI-101", WRITE), 200);

    // Defining tags is limited the same way; reads are not limited.
    assert_eq!(send("PUT", "/tags", READ, &tag("plant/area1/x")).0, 403);
    assert_eq!(send("PUT", "/tags", READ, &tag("derived/max")).0, 204);
    // In a list, one entry outside the prefix refuses the whole list, named.
    let list: Vec<String> = (0..50).map(|i| tag(&format!("derived/n{i}"))).collect();
    let mut bad = list.clone();
    bad[30] = tag("plant/area1/y");
    let (status, text) = send("PUT", "/tags", READ, &format!("[{}]", bad.join(",")));
    assert_eq!(status, 403, "{text}");
    assert!(text.starts_with(r#"entry 30 ("plant/area1/y")"#), "{text}");
    let listed = a
        .get(format!("{base}/tags"))
        .header("Authorization", format!("Bearer {READ}"));
    let listed = listed.call().unwrap().body_mut().read_to_string().unwrap();
    assert!(!listed.contains("derived/n0"), "{listed}");
    let (status, text) = send("PUT", "/tags", READ, &format!("[{}]", list.join(",")));
    assert_eq!(status, 204, "{text}");
    // Metadata too.
    let unit = |t: &str| format!(r#"{{"tag": "{t}", "unit": "degC"}}"#);
    assert_eq!(
        send("PUT", "/tags", READ, &unit("plant/area1/TI-101")).0,
        403
    );
    assert_eq!(send("PUT", "/tags", READ, &unit("derived/max")).0, 204);
    assert_eq!(send("POST", "/points", READ, ok).0, 403);
    assert_eq!(get("/snapshot?tag=plant%2Farea1%2FTI-101", READ), 200);
    assert_eq!(get("/tags", READ), 200);

    // So is deleting them.
    let delete = |tag: &str, token: &str| {
        let r = a.delete(format!("{base}/tags?tag={tag}"));
        let r = r.header("Authorization", format!("Bearer {token}")).call();
        r.unwrap().status().as_u16()
    };
    assert_eq!(delete("plant%2Farea1%2FTI-101", READ), 403);
    assert_eq!(get("/snapshot?tag=plant%2Farea1%2FTI-101", READ), 200);
    assert_eq!(delete("derived%2Favg", READ), 204);

    // A purge applies every tag's deletions: not for a token limited to tags.
    let (status, text) = send("POST", "/purge", READ, "");
    assert_eq!(status, 403, "{text}");
    let (status, text) = send("POST", "/purge", ADMIN, "");
    assert_eq!(status, 200, "{text}");
    assert!(text.contains(r#""tags":["derived/avg"]"#), "{text}");

    stop(server);
    std::fs::remove_dir_all(&tmp).unwrap();
}
