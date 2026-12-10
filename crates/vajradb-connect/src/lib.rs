//! Shared by the VajraDB connectors: the [`Buffer`] that keeps readings on disk until the
//! server has them (store-and-forward), and the [`Client`] that sends batches of readings to a
//! `vajradb-server` over its HTTP API (`POST /points`) and reads its catalog and time
//! [`Unit`] (`GET /tags`), over HTTP or HTTPS, with a bearer token if the server asks for one.
//!
//! A connector appends what it receives to the buffer ([`receive`], or [`append`] for one that
//! groups its messages itself), syncs it, and only then acknowledges it to its source; a sender thread ([`send`]) drains the buffer to the server in order, acking each batch the
//! server has taken (or rejected). Delivery is at least once: a batch sent when the connector
//! is killed, or the server before it answers, is sent again.

mod buffer;
mod health;
mod receiver;
mod sender;

pub use buffer::{Buffer, Mark};
pub use health::{BAD_NOT_CONNECTED, ROOT, check_name, default_name, health};
pub use receiver::{append, receive};
pub use sender::{Counts, send};

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::{fmt, io};

use serde::{Deserialize, Serialize};

/// One reading: the tag, the time as a whole number, the value and its OPC UA quality code
/// (0 is Good). The connectors give and buffer times in milliseconds since the Unix epoch;
/// [`send`] converts them to the server's [`Unit`]. [`Client::send`] sends them as they are.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Reading {
    pub tag: String,
    pub t: i64,
    pub v: f64,
    pub q: u32,
}

/// The unit of a server's timestamps, whole units since the Unix epoch, as its `GET /tags`
/// names it in the `vajradb-time-unit` header: `s`, `ms`, `us` or `ns`. A server without the
/// header is older, and in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Seconds,
    Milliseconds,
    Microseconds,
    Nanoseconds,
}

impl Unit {
    /// The unit with this name, if any.
    pub fn from_name(name: &str) -> Option<Unit> {
        Some(match name {
            "s" => Unit::Seconds,
            "ms" => Unit::Milliseconds,
            "us" => Unit::Microseconds,
            "ns" => Unit::Nanoseconds,
            _ => return None,
        })
    }

    /// `t` milliseconds since the epoch in this unit, rounded down to a whole second for
    /// seconds; `None` if it does not fit (nanoseconds past the year 2262 or before 1677).
    pub fn from_millis(self, t: i64) -> Option<i64> {
        match self {
            Unit::Seconds => Some(t.div_euclid(1000)),
            Unit::Milliseconds => Some(t),
            Unit::Microseconds => t.checked_mul(1000),
            Unit::Nanoseconds => t.checked_mul(1_000_000),
        }
    }
}

/// The header of `GET /tags` naming the server's time unit.
const UNIT_HEADER: &str = "vajradb-time-unit";

/// Why a request failed.
#[derive(Debug, PartialEq)]
pub enum Error {
    /// The server rejected the request (a 4xx answer, with its message): sending it again
    /// will not help. A rejected batch stored nothing.
    Rejected(String),
    /// The server could not be reached or failed (a 5xx answer), or did not take the client's
    /// token (401: a setting to fix, not a bad batch): the request may succeed if sent again.
    Failed(String),
    /// The server took the client's token but does not let it do this (403), such as a token
    /// limited to a prefix writing a tag outside it: a setting to fix, not a bad batch; the
    /// request may succeed if sent again once the token is changed.
    Forbidden(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Rejected(m) => write!(f, "rejected: {m}"),
            Error::Failed(m) => write!(f, "failed: {m}"),
            Error::Forbidden(m) => write!(f, "forbidden: {m}"),
        }
    }
}

impl std::error::Error for Error {}

/// A client of one server's HTTP API.
pub struct Client {
    base: String,
    agent: ureq::Agent,
    /// The `Authorization` header's value, if any.
    bearer: Option<String>,
}

impl Client {
    /// A client of the server at `base`, such as `http://127.0.0.1:8650` or
    /// `https://historian:8650` (a certificate from a public CA; see [`Client::secured`] for
    /// a private one), without a token. Connects lazily: nothing is sent until a request is
    /// made. Each request times out after 30 seconds.
    pub fn new(base: &str) -> Client {
        Client::build(base, None, ureq::tls::RootCerts::WebPki)
    }

    /// Like [`Client::new`], sending `token` (if any) as a bearer token with each request and,
    /// with `ca_file`, trusting only the CA certificates in that PEM file for `https://`.
    /// An error if the file cannot be read or holds no certificate.
    pub fn secured(
        base: &str,
        token: Option<String>,
        ca_file: Option<&Path>,
    ) -> io::Result<Client> {
        let roots = match ca_file {
            Some(f) => ureq::tls::RootCerts::Specific(Arc::new(certificates(f)?)),
            None => ureq::tls::RootCerts::WebPki,
        };
        Ok(Client::build(base, token, roots))
    }

    fn build(base: &str, token: Option<String>, roots: ureq::tls::RootCerts) -> Client {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .tls_config(ureq::tls::TlsConfig::builder().root_certs(roots).build())
            .build()
            .into();
        Client {
            base: base.trim_end_matches('/').to_string(),
            agent,
            bearer: token.map(|t| format!("Bearer {t}")),
        }
    }

    /// The names of the tags in the server's catalog, and the unit of its timestamps
    /// (milliseconds for a server too old to say). An unknown unit is an [`Error::Failed`].
    pub fn tags(&self) -> Result<(HashSet<String>, Unit), Error> {
        #[derive(Deserialize)]
        struct Tag {
            tag: String,
        }
        let mut request = self.agent.get(format!("{}/tags", self.base));
        if let Some(b) = &self.bearer {
            request = request.header("Authorization", b);
        }
        let response = request.call();
        let unit = match &response {
            Ok(r) => r
                .headers()
                .get(UNIT_HEADER)
                .map(|v| v.to_str().unwrap_or("?").to_string()),
            Err(_) => None,
        };
        let body = self.answer(response)?;
        let tags: Vec<Tag> =
            serde_json::from_str(&body).map_err(|e| Error::Failed(format!("GET /tags: {e}")))?;
        let unit = match unit {
            None => Unit::Milliseconds,
            Some(name) => Unit::from_name(&name)
                .ok_or_else(|| Error::Failed(format!("GET /tags: unknown time unit {name:?}")))?,
        };
        Ok((tags.into_iter().map(|t| t.tag).collect(), unit))
    }

    /// Defines `tag` in the server's catalog with the `lossless` codec, or sets it lossless
    /// if it is there (`PUT /tags`), which needs an `admin` token if the server has tokens.
    pub fn define(&self, tag: &str) -> Result<(), Error> {
        let body = serde_json::json!({ "tag": tag, "codec": "lossless" }).to_string();
        let mut request = self
            .agent
            .put(format!("{}/tags", self.base))
            .header("Content-Type", "application/json");
        if let Some(b) = &self.bearer {
            request = request.header("Authorization", b);
        }
        self.answer(request.send(body)).map(drop)
    }

    /// Sends `readings` in one request. On `Ok` the server has them on disk; on an error it
    /// stored none of them. The server rejects the whole batch if any tag is not in its
    /// catalog or any value is not finite, so filter those out first.
    pub fn send(&self, readings: &[Reading]) -> Result<(), Error> {
        let body = serde_json::to_string(readings).expect("readings serialize");
        let mut request = self
            .agent
            .post(format!("{}/points", self.base))
            .header("Content-Type", "application/json");
        if let Some(b) = &self.bearer {
            request = request.header("Authorization", b);
        }
        self.answer(request.send(body)).map(drop)
    }

    /// The body of a successful answer, or the error.
    fn answer(
        &self,
        response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<String, Error> {
        let mut response = response.map_err(|e| Error::Failed(e.to_string()))?;
        let status = response.status();
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|e| Error::Failed(e.to_string()))?;
        match status.as_u16() {
            200..300 => Ok(body),
            401 => Err(Error::Failed(format!("{status}: {body}"))),
            403 => Err(Error::Forbidden(format!("{status}: {body}"))),
            400..500 => Err(Error::Rejected(format!("{status}: {body}"))),
            _ => Err(Error::Failed(format!("{status}: {body}"))),
        }
    }
}

/// The certificates in a PEM file; an error if there are none.
fn certificates(file: &Path) -> io::Result<Vec<ureq::tls::Certificate<'static>>> {
    let bad = |e: String| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {e}", file.display()),
        )
    };
    let pem = std::fs::read(file).map_err(|e| bad(e.to_string()))?;
    let mut certs = vec![];
    for item in ureq::tls::parse_pem(&pem) {
        if let ureq::tls::PemItem::Certificate(c) = item.map_err(|e| bad(e.to_string()))? {
            certs.push(c);
        }
    }
    if certs.is_empty() {
        return Err(bad("no certificate".into()));
    }
    Ok(certs)
}

/// A secret such as a token or a password, never taken on the command line (where other
/// users see it in the process list): the contents of `file` if given, with surrounding
/// whitespace (a final newline) removed; else the environment variable `var`, if set and not
/// empty; else `None`. An error if the file cannot be read or is empty.
pub fn secret(var: &str, file: Option<&Path>) -> io::Result<Option<String>> {
    if let Some(f) = file {
        let s = std::fs::read_to_string(f)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", f.display())))?;
        let s = s.trim();
        if s.is_empty() {
            let e = format!("{}: empty", f.display());
            return Err(io::Error::new(io::ErrorKind::InvalidData, e));
        }
        return Ok(Some(s.to_string()));
    }
    Ok(std::env::var(var).ok().filter(|s| !s.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreachable_server_fails_and_may_be_retried() {
        // Port 9 (discard) on localhost: nothing listens there in a test environment.
        let client = Client::new("http://127.0.0.1:9/");
        assert!(matches!(client.tags(), Err(Error::Failed(_))));
        let r = Reading {
            tag: "a".into(),
            t: 1,
            v: 1.0,
            q: 0,
        };
        assert!(matches!(client.send(&[r]), Err(Error::Failed(_))));
    }

    #[test]
    fn a_refused_token_fails_and_may_be_retried() {
        // A server that answers each request with 401, then 403, then 400.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for status in ["401 Unauthorized", "403 Forbidden", "400 Bad Request"] {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0; 4096];
                let _ = std::io::Read::read(&mut s, &mut buf);
                let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\n\r\nno");
                std::io::Write::write_all(&mut s, answer.as_bytes()).unwrap();
            }
        });
        let client = Client::secured(&base, Some("t".into()), None).unwrap();
        assert!(matches!(client.tags(), Err(Error::Failed(_))));
        assert!(matches!(client.tags(), Err(Error::Forbidden(_))));
        assert!(matches!(client.tags(), Err(Error::Rejected(_))));
    }

    #[test]
    fn the_unit_comes_from_the_header_and_milliseconds_without_one() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for header in [
                "vajradb-time-unit: s\r\n",
                "",
                "vajradb-time-unit: fortnights\r\n",
            ] {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0; 4096];
                let _ = std::io::Read::read(&mut s, &mut buf);
                let body = r#"[{"tag":"a","codec":"lossless"}]"#;
                let answer = format!(
                    "HTTP/1.1 200 OK\r\n{header}Content-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                std::io::Write::write_all(&mut s, answer.as_bytes()).unwrap();
            }
        });
        let client = Client::new(&base);
        let a = HashSet::from(["a".to_string()]);
        assert_eq!(client.tags(), Ok((a.clone(), Unit::Seconds)));
        assert_eq!(client.tags(), Ok((a, Unit::Milliseconds)));
        assert!(matches!(client.tags(), Err(Error::Failed(_))));
    }

    #[test]
    fn milliseconds_convert_to_each_unit() {
        let t = 1_700_000_000_123;
        assert_eq!(Unit::Seconds.from_millis(t), Some(1_700_000_000));
        assert_eq!(Unit::Seconds.from_millis(-1), Some(-1)); // down, before the epoch too
        assert_eq!(Unit::Milliseconds.from_millis(t), Some(t));
        assert_eq!(Unit::Microseconds.from_millis(t), Some(t * 1000));
        assert_eq!(Unit::Nanoseconds.from_millis(t), Some(t * 1_000_000));
        assert_eq!(Unit::Nanoseconds.from_millis(i64::MAX / 1000), None);
    }

    #[test]
    fn a_secret_comes_from_its_file_or_else_its_variable() {
        let dir = std::env::temp_dir().join(format!("vajradb-secret-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("token");
        std::fs::write(&f, "  s3cret\n").unwrap();
        // PATH is set in any test environment; a name nobody sets is not.
        assert_eq!(secret("PATH", Some(&f)).unwrap().as_deref(), Some("s3cret"));
        assert_eq!(secret("VAJRADB_TEST_UNSET_42", None).unwrap(), None);
        assert!(secret("PATH", None).unwrap().is_some());
        std::fs::write(&f, "\n").unwrap();
        assert!(secret("PATH", Some(&f)).is_err());
        assert!(secret("PATH", Some(&dir.join("missing"))).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_ca_file_must_hold_a_certificate() {
        let dir = std::env::temp_dir().join(format!("vajradb-ca-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("ca.pem");
        std::fs::write(&f, "not a certificate").unwrap();
        assert!(Client::secured("https://x", None, Some(&f)).is_err());
        let cert = rcgen::generate_simple_self_signed(vec!["x".into()]).unwrap();
        std::fs::write(&f, cert.cert.pem()).unwrap();
        assert!(Client::secured("https://x", Some("t".into()), Some(&f)).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
