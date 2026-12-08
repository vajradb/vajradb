//! Talking to `vajradb-server` over HTTP: plain `http://`, through ureq.

use vajradb::file::Result;

/// A server, from a URL such as `http://127.0.0.1:8650`.
pub struct Server {
    base: String,
    agent: ureq::Agent,
}

impl Server {
    /// The server at `url`: `http://HOST[:PORT][/PREFIX]`. An error for any other scheme.
    pub fn new(url: &str) -> Result<Server> {
        if !url.starts_with("http://") {
            return Err(format!("{url}: only http:// URLs are supported").into());
        }
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        Ok(Server {
            base: url.trim_end_matches('/').to_string(),
            agent,
        })
    }

    /// Sends `method path` (`GET`, `PUT` or `POST`) with a JSON `body` and returns the
    /// answer's body; an error, with the server's message, unless the status is 2xx.
    pub fn send(&self, method: &str, path: &str, body: &[u8]) -> Result<Vec<u8>> {
        let url = format!("{}{path}", self.base);
        let json = ("Content-Type", "application/json");
        let answer = match method {
            "GET" => self.agent.get(&url).call(),
            "PUT" => self.agent.put(&url).header(json.0, json.1).send(body),
            "POST" => self.agent.post(&url).header(json.0, json.1).send(body),
            _ => return Err(format!("unsupported method {method}").into()),
        };
        let mut answer = answer.map_err(|e| format!("cannot reach {}: {e}", self.base))?;
        let status = answer.status().as_u16();
        // No size cap: an export reads a tag's whole history in one answer (ureq's default is
        // 10 MB).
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
