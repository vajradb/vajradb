//! `vajradb-cli mcp`: an MCP server on stdin and stdout, for clients that only launch local
//! servers, relaying each message to a VajraDB server's `/mcp` over HTTP or HTTPS. The tools
//! stay defined in the server alone; this is a transport. Described in the user guide
//! (docs/user/mcp.md); why a relay, in docs/design.md.

use std::io::{BufRead, Write};

use serde_json::{Value, json};
use vajradb::file::Result;

use crate::{Args, USAGE};

/// Methods whose `Mcp-Name` header is `params.name`, `params.uri` or `params.taskId`.
const NAMED: [(&str, &str); 8] = [
    ("tools/call", "name"),
    ("prompts/get", "name"),
    ("resources/read", "uri"),
    ("resources/subscribe", "uri"),
    ("resources/unsubscribe", "uri"),
    ("tasks/get", "taskId"),
    ("tasks/update", "taskId"),
    ("tasks/cancel", "taskId"),
];

/// Relays newline-delimited JSON-RPC messages from stdin to the server until stdin ends,
/// writing each answer on stdout, one message per line, and nothing else there (errors go to
/// stderr). A request the server cannot answer (unreachable, a refused token) gets a
/// JSON-RPC error with its id, so the client never waits for it.
pub(crate) fn run(a: Args) -> Result<()> {
    if !a.files.is_empty() {
        return Err(format!("mcp takes no files\n{USAGE}").into());
    }
    let server = a.server()?;
    // The protocol revision the handshake agreed, sent with every later message.
    let mut version: Option<String> = None;
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(m) => m,
            Err(e) => {
                let e = json!({"jsonrpc": "2.0", "id": null,
                    "error": {"code": -32700, "message": format!("parse error: {e}")}});
                writeln!(out, "{e}")?;
                out.flush()?;
                continue;
            }
        };
        for answer in relay(&server, &message, line.as_bytes(), &mut version) {
            writeln!(out, "{answer}")?;
        }
        out.flush()?;
    }
    Ok(())
}

/// Sends one message to `/mcp` with the headers a Streamable HTTP client sends; returns the
/// messages to write back: the server's answer, none for a notification, or an error.
fn relay(
    server: &crate::http::Server,
    message: &Value,
    body: &[u8],
    version: &mut Option<String>,
) -> Vec<Value> {
    let method = message["method"].as_str();
    let params = &message["params"];
    let meta = &params["_meta"]["io.modelcontextprotocol/protocolVersion"];
    let mut headers = vec![("Accept", "application/json, text/event-stream")];
    if let Some(v) = meta.as_str().or(version.as_deref()) {
        headers.push(("MCP-Protocol-Version", v));
    }
    if let Some(m) = method {
        headers.push(("Mcp-Method", m));
        let key = NAMED.iter().find(|(n, _)| *n == m).map(|(_, k)| *k);
        // ponytail: a name that is not plain ASCII goes without its header (the protocol
        // wants it in base64); the server's tools are named in ASCII.
        let name = key.and_then(|k| params[k].as_str());
        if let Some(name) = name.filter(|n| n.bytes().all(|b| (0x20..0x7f).contains(&b))) {
            headers.push(("Mcp-Name", name));
        }
    }
    let id = message.get("id").filter(|_| method.is_some()).cloned();
    let fail = |e: String| {
        eprintln!("vajradb-cli: {e}");
        id.iter()
            .map(|id| json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": e}}))
            .collect()
    };
    let (status, kind, answer) = match server.post("/mcp", &headers, body) {
        Ok(a) => a,
        Err(e) => return fail(e.to_string()),
    };
    // A JSON body, or an event stream's data lines; empty for a notification (202).
    let text = String::from_utf8_lossy(&answer);
    let parsed: Vec<Value> = if kind.starts_with("text/event-stream") {
        text.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .filter_map(|d| serde_json::from_str(d.trim()).ok())
            .collect()
    } else {
        serde_json::from_str(&text).into_iter().collect()
    };
    let parsed: Vec<Value> = parsed
        .into_iter()
        .filter(|v| v["jsonrpc"] == "2.0")
        .collect();
    if parsed.is_empty() && !(200..300).contains(&status) {
        return fail(format!("/mcp: {status} {}", text.trim()));
    }
    if method == Some("initialize")
        && let Some(v) = parsed
            .first()
            .and_then(|a| a["result"]["protocolVersion"].as_str())
    {
        *version = Some(v.to_string());
    }
    parsed
}
