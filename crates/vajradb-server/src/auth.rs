//! Bearer tokens and their roles, read from the tokens file (`--tokens`). The file holds only
//! each token's SHA-256 hash, so it is not a secret by itself. Described in the user guide
//! (docs/user/server.md); why SHA-256 is enough is in docs/design.md.

use std::fmt;
use std::path::Path;

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

/// What a token may do. Each role may do what the ones before it may.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// Every query and `GET /tags`.
    Read,
    /// And `POST /points`: write readings.
    Write,
    /// And `PUT /tags`: change the catalog.
    Admin,
}

impl Role {
    const ALL: [Role; 3] = [Role::Read, Role::Write, Role::Admin];

    fn name(self) -> &'static str {
        match self {
            Role::Read => "read",
            Role::Write => "write",
            Role::Admin => "admin",
        }
    }

    /// The role a request needs.
    fn needed(method: &Method, path: &str) -> Role {
        match (method, path) {
            (&Method::PUT, "/tags") => Role::Admin,
            (&Method::POST, "/points") => Role::Write,
            _ => Role::Read,
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The tokens the server accepts: each one's SHA-256 hash and role.
#[derive(Debug)]
pub struct Tokens(Vec<([u8; 32], Role)>);

impl Tokens {
    /// Reads a tokens file: one token per line, as `HASH ROLE NAME`: the token's SHA-256 in
    /// 64 hex digits, `read`, `write` or `admin`, and a name for people (optional, may hold
    /// spaces). Blank lines and lines starting with `#` are skipped. An error, naming the
    /// line, for anything else; a file with no tokens is an error too, since it would lock
    /// every client out.
    pub fn load(path: &Path) -> Result<Tokens, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let tokens = Tokens::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        if tokens.0.is_empty() {
            return Err(format!("{}: no tokens", path.display()));
        }
        Ok(tokens)
    }

    fn parse(text: &str) -> Result<Tokens, String> {
        let mut tokens = vec![];
        for (i, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let bad = |what: &str| format!("line {}: {what}", i + 1);
            let mut fields = line.split_whitespace();
            let hash = fields.next().unwrap_or_default();
            let hash =
                hex32(hash).ok_or_else(|| bad("expected a SHA-256 hash in 64 hex digits"))?;
            let role = fields.next().unwrap_or_default();
            let role = Role::ALL
                .into_iter()
                .find(|r| r.name() == role)
                .ok_or_else(|| bad("expected a role: read, write or admin"))?;
            tokens.push((hash, role));
        }
        Ok(Tokens(tokens))
    }

    /// The role of `token`, or `None` if it is not one of these. Takes the same time
    /// whichever token matches, or none: every hash is compared, each in constant time.
    pub fn role(&self, token: &str) -> Option<Role> {
        let hash = sha256(token.as_bytes());
        let mut role = None;
        for (h, r) in &self.0 {
            if equal(h, &hash) {
                role = Some(*r);
            }
        }
        role
    }
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, data)
        .as_ref()
        .try_into()
        .expect("SHA-256 is 32 bytes")
}

/// Compares two hashes in constant time.
fn equal(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

fn hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// Middleware: 401 without a known bearer token, 403 if its role is too low for the request.
/// A request let through carries the token's [`Role`] in its extensions (MCP's tools are
/// listed and allowed by it).
pub async fn check(
    State(tokens): State<Arc<Tokens>>,
    mut request: Request,
    next: Next,
) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let need = Role::needed(request.method(), request.uri().path());
    match token.and_then(|t| tokens.role(t.trim())) {
        None => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "a valid token is needed (Authorization: Bearer TOKEN)",
        )
            .into_response(),
        Some(role) if role < need => (
            StatusCode::FORBIDDEN,
            format!("this needs the {need} role; the token's role is {role}"),
        )
            .into_response(),
        Some(role) => {
            request.extensions_mut().insert(role);
            next.run(request).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(h: [u8; 32]) -> String {
        h.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn a_token_has_the_role_of_its_line() {
        let text = format!(
            "# comment\n\n{} read dashboards\n  {} admin  ops team  \n",
            hex(sha256(b"r")),
            hex(sha256(b"a")).to_uppercase()
        );
        let t = Tokens::parse(&text).unwrap();
        assert_eq!(t.role("r"), Some(Role::Read));
        assert_eq!(t.role("a"), Some(Role::Admin));
        assert_eq!(t.role("x"), None);
        assert_eq!(t.role(""), None);
    }

    #[test]
    fn a_bad_line_is_an_error_naming_it() {
        let h = hex(sha256(b"r"));
        assert!(
            Tokens::parse(&format!("{h} read\n{h} owner"))
                .unwrap_err()
                .starts_with("line 2:")
        );
        assert!(
            Tokens::parse("abc read")
                .unwrap_err()
                .starts_with("line 1:")
        );
        assert!(Tokens::parse(&h).is_err());
        assert!(Tokens::parse(&format!("{}é read", &h[..62])).is_err());
    }

    #[test]
    fn roles_cover_the_ones_below() {
        assert_eq!(Role::needed(&Method::GET, "/tags"), Role::Read);
        assert_eq!(Role::needed(&Method::POST, "/points"), Role::Write);
        assert_eq!(Role::needed(&Method::PUT, "/tags"), Role::Admin);
        assert!(Role::Read < Role::Write && Role::Write < Role::Admin);
    }
}
