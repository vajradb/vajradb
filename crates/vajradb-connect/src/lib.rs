//! Shared by the VajraDB connectors: the [`Buffer`] that keeps readings on disk until the
//! server has them (store-and-forward), and the [`Client`] that sends batches of readings to a
//! `vajradb-server` over its HTTP API (`POST /points`) and reads its catalog (`GET /tags`).
//!
//! A connector appends what it receives to the buffer, syncs it, and only then acknowledges it
//! to its source; a sender drains the buffer to the server in order, acking each batch the
//! server has taken (or rejected). Delivery is at least once: a batch sent when the connector
//! is killed, or the server before it answers, is sent again.

mod buffer;

pub use buffer::{Buffer, Mark};

use std::collections::HashSet;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// One reading as the server takes it: the tag, the time as a whole number (the connectors
/// use milliseconds since the Unix epoch), the value and its OPC UA quality code (0 is Good).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Reading {
    pub tag: String,
    pub t: i64,
    pub v: f64,
    pub q: u32,
}

/// Why a request failed.
#[derive(Debug, PartialEq)]
pub enum Error {
    /// The server rejected the request (a 4xx answer, with its message): sending it again
    /// will not help. A rejected batch stored nothing.
    Rejected(String),
    /// The server could not be reached or failed (a 5xx answer): the request may succeed if
    /// sent again.
    Failed(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Rejected(m) => write!(f, "rejected: {m}"),
            Error::Failed(m) => write!(f, "failed: {m}"),
        }
    }
}

impl std::error::Error for Error {}

/// A client of one server's HTTP API.
pub struct Client {
    base: String,
    agent: ureq::Agent,
}

impl Client {
    /// A client of the server at `base`, such as `http://127.0.0.1:8650`. Connects lazily:
    /// nothing is sent until a request is made. Each request times out after 30 seconds.
    pub fn new(base: &str) -> Client {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .into();
        Client {
            base: base.trim_end_matches('/').to_string(),
            agent,
        }
    }

    /// The names of the tags in the server's catalog.
    pub fn tags(&self) -> Result<HashSet<String>, Error> {
        #[derive(Deserialize)]
        struct Tag {
            tag: String,
        }
        let body = self.answer(self.agent.get(format!("{}/tags", self.base)).call())?;
        let tags: Vec<Tag> =
            serde_json::from_str(&body).map_err(|e| Error::Failed(format!("GET /tags: {e}")))?;
        Ok(tags.into_iter().map(|t| t.tag).collect())
    }

    /// Sends `readings` in one request. On `Ok` the server has them on disk; on an error it
    /// stored none of them. The server rejects the whole batch if any tag is not in its
    /// catalog or any value is not finite, so filter those out first.
    pub fn send(&self, readings: &[Reading]) -> Result<(), Error> {
        let body = serde_json::to_string(readings).expect("readings serialize");
        let request = self
            .agent
            .post(format!("{}/points", self.base))
            .header("Content-Type", "application/json")
            .send(body);
        self.answer(request).map(drop)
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
            400..500 => Err(Error::Rejected(format!("{status}: {body}"))),
            _ => Err(Error::Failed(format!("{status}: {body}"))),
        }
    }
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
}
