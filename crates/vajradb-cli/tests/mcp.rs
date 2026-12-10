//! Drives `vajradb-cli mcp` as a stdio MCP client would (initialize, the initialized
//! notification, tools/list, tools/call), relayed to the server binary, which requires a
//! token: the tools are the server's, as its role allows, a write lands in the server, and a
//! wrong token or an unreachable server answers each request with an error.
//!
//! Needs `vajradb-server` built next to `vajradb-cli`, as `cargo test` at the workspace root
//! does.
#![cfg(unix)]

#[path = "../../../tests/first_lines.rs"]
mod first_lines;
use first_lines::first_lines;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

const WRITE: &str = "write-token-0123456789abcdef0123456789abcdef";
const ADMIN: &str = "admin-token-0123456789abcdef0123456789abcdef";

fn hex_sha256(s: &str) -> String {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, s.as_bytes());
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The relay, talking to `url` with the token in `token_file`.
struct Relay {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Relay {
    fn start(url: &str, token_file: &Path) -> Relay {
        let mut child = Command::new(env!("CARGO_BIN_EXE_vajradb-cli"))
            .args(["mcp", "--server", url])
            .args(["--token-file", token_file.to_str().unwrap()])
            .env_remove("VAJRADB_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Relay {
            child,
            stdin,
            stdout,
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
    }

    /// The next line on stdout, which must be one JSON-RPC message.
    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    }

    /// Sends a request and returns its answer, checking it carries the request's id.
    fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let answer = self.read();
        assert_eq!(answer["id"], id, "{answer}");
        answer
    }

    /// Closes stdin; the relay must exit cleanly, having written nothing more.
    fn close(self) {
        let Relay {
            mut child,
            stdin,
            mut stdout,
        } = self;
        drop(stdin);
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
        assert_eq!(rest, "");
        assert!(child.wait().unwrap().success());
    }
}

fn initialize(relay: &mut Relay) -> Value {
    let init = relay.request(
        0,
        "initialize",
        json!({"protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"}}),
    );
    relay.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    init
}

#[test]
fn the_relay_serves_the_servers_tools_on_stdio() {
    let tmp = std::env::temp_dir().join(format!("vajradb-cli-mcp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let tokens = format!("{} write\n{} admin\n", hex_sha256(WRITE), hex_sha256(ADMIN));
    std::fs::write(tmp.join("tokens"), tokens).unwrap();
    std::fs::write(tmp.join("write.token"), WRITE).unwrap();
    std::fs::write(tmp.join("admin.token"), ADMIN).unwrap();
    std::fs::write(tmp.join("wrong.token"), "wrong").unwrap();

    let exe = Path::new(env!("CARGO_BIN_EXE_vajradb-cli")).with_file_name("vajradb-server");
    assert!(
        exe.exists(),
        "{} missing: build vajradb-server",
        exe.display()
    );
    let data = tmp.join("data");
    let mut server = Command::new(exe)
        .args(["--dir", data.to_str().unwrap(), "--listen", "127.0.0.1:0"])
        .args(["--tokens", tmp.join("tokens").to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let line = first_lines(&mut server, 1).remove(0);
    let url = format!(
        "http://{}",
        line.trim().strip_prefix("listening on ").unwrap()
    );

    // An admin token defines the tag.
    let mut relay = Relay::start(&url, &tmp.join("admin.token"));
    initialize(&mut relay);
    let defined = relay.request(
        1,
        "tools/call",
        json!({"name": "define_tag", "arguments": {"tag": "flow", "codec": "lossless"}}),
    );
    assert_eq!(
        defined["result"]["structuredContent"],
        json!({"defined": "flow"})
    );
    relay.close();

    let mut relay = Relay::start(&url, &tmp.join("write.token"));
    let init = initialize(&mut relay);
    assert_eq!(init["result"]["serverInfo"]["name"], "vajradb", "{init}");
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");

    // The server's tools, as the write role allows: the queries and writing readings.
    let tools = relay.request(1, "tools/list", json!({}));
    let names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 13, "{tools}");
    assert!(names.contains(&"write_readings") && !names.contains(&"define_tag"));

    let call = |relay: &mut Relay, id, name: &str, arguments: Value| {
        let r = relay.request(
            id,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        );
        r["result"]["structuredContent"].clone()
    };
    let written = call(
        &mut relay,
        2,
        "write_readings",
        json!({"readings": [{"tag": "flow", "t": 5, "v": 1.25}, {"tag": "flow", "t": 6, "v": 2.5}]}),
    );
    assert_eq!(written, json!({"written": 2}));
    let recorded = call(
        &mut relay,
        3,
        "recorded",
        json!({"tag": "flow", "start": 0, "end": 10}),
    );
    assert_eq!(
        recorded["points"],
        json!([{"t": 5, "v": 1.25, "q": 0}, {"t": 6, "v": 2.5, "q": 0}])
    );
    // A tool above the role is refused, as the server refuses it.
    let refused = relay.request(
        4,
        "tools/call",
        json!({"name": "define_tag", "arguments": {"tag": "x", "codec": "lossless"}}),
    );
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    // A line that is not JSON gets a parse error, and the relay goes on.
    writeln!(relay.stdin, "not json").unwrap();
    assert_eq!(relay.read()["error"]["code"], -32700);
    assert_eq!(relay.request(5, "ping", json!({}))["result"], json!({}));
    // The 2026-07-28 revision, each request carrying its version: the relay sends the
    // headers it needs.
    let meta = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}});
    let r = relay.request(
        6,
        "tools/call",
        json!({"name": "recorded", "arguments": {"tag": "flow", "start": 0, "end": 10}, "_meta": meta}),
    );
    assert_eq!(r["result"]["structuredContent"], recorded, "{r}");
    relay.close();

    // A wrong token: each request is answered with an error naming the status.
    let mut relay = Relay::start(&url, &tmp.join("wrong.token"));
    let init = initialize(&mut relay);
    assert!(
        init["error"]["message"].as_str().unwrap().contains("401"),
        "{init}"
    );
    relay.close();

    let pid = server.id().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(server.wait().unwrap().success());

    // The server gone: the same, with the reason.
    let mut relay = Relay::start(&url, &tmp.join("write.token"));
    let ping = relay.request(7, "ping", json!({}));
    assert!(
        ping["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cannot reach"),
        "{ping}"
    );
    relay.close();
    std::fs::remove_dir_all(&tmp).unwrap();
}
