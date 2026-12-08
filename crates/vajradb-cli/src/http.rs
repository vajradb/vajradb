//! Talking to `vajradb-server` over HTTP or HTTPS, through ureq.

use std::sync::Arc;

use ureq::tls::{PemItem, RootCerts, TlsConfig};
use vajradb::file::Result;

/// A server, from a URL such as `http://127.0.0.1:8650`.
pub struct Server {
    base: String,
    agent: ureq::Agent,
    /// The `Authorization` header's value, if any.
    bearer: Option<String>,
}

impl Server {
    /// The server at `url`: `http://` or `https://HOST[:PORT][/PREFIX]`, an error for any
    /// other scheme. Sends `token`, if any, as a bearer token. For `https://` it trusts the
    /// CA certificates in the PEM file `ca` if given (an error if it holds none), else the
    /// public CAs.
    pub fn new(url: &str, ca: Option<&str>, token: Option<String>) -> Result<Server> {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(format!("{url}: only http:// and https:// URLs are supported").into());
        }
        let roots = match ca {
            None => RootCerts::WebPki,
            Some(file) => {
                let pem = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
                let mut certs = vec![];
                for item in ureq::tls::parse_pem(&pem) {
                    if let PemItem::Certificate(c) = item.map_err(|e| format!("{file}: {e}"))? {
                        certs.push(c);
                    }
                }
                if certs.is_empty() {
                    return Err(format!("{file}: no certificate").into());
                }
                RootCerts::Specific(Arc::new(certs))
            }
        };
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .tls_config(TlsConfig::builder().root_certs(roots).build())
            .build()
            .into();
        Ok(Server {
            base: url.trim_end_matches('/').to_string(),
            agent,
            bearer: token.map(|t| format!("Bearer {t}")),
        })
    }

    /// Sends `method path` (`GET`, `PUT` or `POST`) with a JSON `body` and returns the
    /// answer's body; an error, with the server's message, unless the status is 2xx.
    pub fn send(&self, method: &str, path: &str, body: &[u8]) -> Result<Vec<u8>> {
        let url = format!("{}{path}", self.base);
        let json = ("Content-Type", "application/json");
        let answer = match method {
            "GET" => self.auth(self.agent.get(&url)).call(),
            "PUT" => self
                .auth(self.agent.put(&url))
                .header(json.0, json.1)
                .send(body),
            "POST" => self
                .auth(self.agent.post(&url))
                .header(json.0, json.1)
                .send(body),
            _ => return Err(format!("unsupported method {method}").into()),
        };
        let mut answer = answer.map_err(|e| format!("cannot reach {}: {e}", self.base))?;
        let status = answer.status().as_u16();
        // No size cap (ureq's default is 10 MB): an export page holds about `--page` points,
        // but more where the data gets denser: an answer read before the page size adapts.
        let body = answer
            .body_mut()
            .with_config()
            .limit(u64::MAX)
            .read_to_vec()?;
        if !(200..300).contains(&status) {
            let message = String::from_utf8_lossy(&body);
            return Err(format!("{method} {path}: {status} {message}").into());
        }
        Ok(body)
    }

    /// POSTs a JSON `body` to `path` with `headers` and returns the answer as it is, whatever
    /// its status: the status, the `Content-Type` and the body. An error only if the server
    /// cannot be reached or the body cannot be read.
    pub fn post(
        &self,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<(u16, String, Vec<u8>)> {
        let mut request = self
            .auth(self.agent.post(format!("{}{path}", self.base)))
            .header("Content-Type", "application/json");
        for (k, v) in headers {
            request = request.header(*k, *v);
        }
        let mut answer = request
            .send(body)
            .map_err(|e| format!("cannot reach {}: {e}", self.base))?;
        let kind = answer.headers().get("content-type");
        let kind = kind.and_then(|k| k.to_str().ok()).unwrap_or("").to_string();
        let body = answer.body_mut().read_to_vec()?;
        Ok((answer.status().as_u16(), kind, body))
    }

    /// The unit of the server's times, as `GET /tags` names it (`s`, `ms`, `us` or `ns`);
    /// `ms` for a server too old to say.
    pub fn unit(&self) -> Result<String> {
        let url = format!("{}/tags", self.base);
        let mut answer = self
            .auth(self.agent.get(&url))
            .call()
            .map_err(|e| format!("cannot reach {}: {e}", self.base))?;
        let status = answer.status().as_u16();
        if !(200..300).contains(&status) {
            let message = answer.body_mut().read_to_string().unwrap_or_default();
            return Err(format!("GET /tags: {status} {message}").into());
        }
        let unit = answer.headers().get("vajradb-time-unit");
        Ok(unit.map_or("ms", |u| u.to_str().unwrap_or("?")).to_string())
    }

    /// `r` with the bearer token, if any.
    fn auth<B>(&self, r: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match &self.bearer {
            Some(b) => r.header("Authorization", b),
            None => r,
        }
    }
}

/// `s` percent-encoded for a URL query value.
pub fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
