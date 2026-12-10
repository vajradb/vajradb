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
    /// And `PUT /tags`, `DELETE /tags` and `POST /purge`: change the catalog and the archive.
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
            (&Method::PUT | &Method::DELETE, "/tags") | (&Method::POST, "/purge") => Role::Admin,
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

/// The tags a token may write, define and delete: those whose names start with its prefix, or every
/// tag. Reads are not limited.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tags(Option<Arc<str>>);

impl Tags {
    /// The prefix, or `None` for every tag.
    pub fn prefix(&self) -> Option<&str> {
        self.0.as_deref()
    }

    /// `Ok` if the token may write every one of `tags`; otherwise a message naming the first
    /// it may not.
    pub fn check<'a>(&self, mut tags: impl Iterator<Item = &'a str>) -> Result<(), String> {
        let Some(prefix) = self.prefix() else {
            return Ok(());
        };
        match tags.find(|t| !t.starts_with(prefix)) {
            None => Ok(()),
            Some(t) => Err(format!(
                "the token may only write tags starting with {prefix:?}, and {t:?} does not"
            )),
        }
    }
}

/// The tokens the server accepts: each one's SHA-256 hash, role and tags.
#[derive(Debug)]
pub struct Tokens(Vec<([u8; 32], Role, Tags)>);

impl Tokens {
    /// Reads a tokens file: one token per line, as `HASH ROLE NAME`: the token's SHA-256 in
    /// 64 hex digits, `read`, `write` or `admin`, and a name for people (optional, may hold
    /// spaces). `write` and `admin` may be followed by `:PREFIX`, limiting the tags the token
    /// may write and define to those starting with it ([`Tags`]); a `read` token may not, since
    /// reads are not limited. Blank lines and lines starting with `#` are skipped. An error, naming the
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
            let field = fields.next().unwrap_or_default();
            let (role, prefix) = match field.split_once(':') {
                Some((role, prefix)) => (role, Some(prefix)),
                None => (field, None),
            };
            let role = Role::ALL
                .into_iter()
                .find(|r| r.name() == role)
                .ok_or_else(|| bad("expected a role: read, write or admin"))?;
            let tags = match prefix {
                None => Tags(None),
                Some("") => return Err(bad("expected a tag prefix after the role's ':'")),
                Some(_) if role == Role::Read => {
                    return Err(bad("a read token cannot be limited to tags: reads are not"));
                }
                Some(p) => Tags(Some(p.into())),
            };
            tokens.push((hash, role, tags));
        }
        Ok(Tokens(tokens))
    }

    /// The role and tags of `token`, or `None` if it is not one of these. Takes the same
    /// time whichever token matches, or none: every hash is compared, each in constant time.
    pub fn role(&self, token: &str) -> Option<(Role, Tags)> {
        let hash = sha256(token.as_bytes());
        let mut found = None;
        for (h, r, t) in &self.0 {
            if equal(h, &hash) {
                found = Some((*r, t));
            }
        }
        found.map(|(r, t)| (r, t.clone()))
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
/// A request let through carries the token's [`Role`] and [`Tags`] in its extensions (MCP's
/// tools are listed and allowed by the role; writes check the tags).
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
        Some((role, _)) if role < need => (
            StatusCode::FORBIDDEN,
            format!("this needs the {need} role; the token's role is {role}"),
        )
            .into_response(),
        Some((role, tags)) => {
            request.extensions_mut().insert(role);
            request.extensions_mut().insert(tags);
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
        assert_eq!(t.role("r"), Some((Role::Read, Tags(None))));
        assert_eq!(t.role("a"), Some((Role::Admin, Tags(None))));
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
    fn a_token_can_be_limited_to_a_prefix_for_writes() {
        let text = format!(
            "{} write:plant/area1/ line 1\n{} admin:derived/\n",
            hex(sha256(b"w")),
            hex(sha256(b"a"))
        );
        let t = Tokens::parse(&text).unwrap();
        let (role, tags) = t.role("w").unwrap();
        assert_eq!(role, Role::Write);
        assert_eq!(tags.prefix(), Some("plant/area1/"));
        assert!(
            tags.check(["plant/area1/TI-101", "plant/area1/x"].into_iter())
                .is_ok()
        );
        let e = tags
            .check(["plant/area1/a", "plant/area2/b"].into_iter())
            .unwrap_err();
        assert!(e.contains("plant/area2/b"), "{e}");
        assert_eq!(t.role("a").unwrap().1.prefix(), Some("derived/"));
        assert!(Tags(None).check(["anything"].into_iter()).is_ok());

        let h = hex(sha256(b"r"));
        for bad in ["read:plant/", "write:", "owner:plant/"] {
            let e = Tokens::parse(&format!("{h} {bad}")).unwrap_err();
            assert!(e.starts_with("line 1:"), "{bad}: {e}");
        }
    }

    #[test]
    fn roles_cover_the_ones_below() {
        assert_eq!(Role::needed(&Method::GET, "/tags"), Role::Read);
        assert_eq!(Role::needed(&Method::POST, "/points"), Role::Write);
        assert_eq!(Role::needed(&Method::PUT, "/tags"), Role::Admin);
        assert!(Role::Read < Role::Write && Role::Write < Role::Admin);
    }
}

/// Middleware for a server listening on a loopback address: answers `403` to a request whose
/// `Host` (or, over HTTP/2, authority) is not a loopback name (`localhost`, `127.0.0.0/8`,
/// `::1`, any port), so a web page whose domain name resolves to 127.0.0.1 cannot read or
/// write the server from a browser (DNS rebinding). A request naming no host is refused too.
pub(crate) async fn loopback_host(request: Request, next: Next) -> Response {
    let host = (request.headers().get(header::HOST))
        .and_then(|h| h.to_str().ok())
        .or_else(|| request.uri().authority().map(|a| a.as_str()));
    if host.is_some_and(is_loopback_host) {
        next.run(request).await
    } else {
        let msg = "this server listens on a loopback address and answers only requests naming a \
                   loopback host (localhost, 127.0.0.1 or [::1])";
        (StatusCode::FORBIDDEN, msg).into_response()
    }
}

/// Whether `host` (a `Host` header: a name or address, optionally with a port) names the
/// local machine's loopback interface.
fn is_loopback_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => host.rsplit_once(':').map_or(host, |(name, _)| name),
    };
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod host_tests {
    use super::is_loopback_host;

    #[test]
    fn loopback_hosts() {
        for h in [
            "localhost",
            "LOCALHOST:8650",
            "127.0.0.1",
            "127.1.2.3:80",
            "[::1]",
            "[::1]:8650",
        ] {
            assert!(is_loopback_host(h), "{h}");
        }
        for h in [
            "",
            "example.com",
            "localhost.example.com:8650",
            "10.0.0.1",
            "[::2]:80",
            "127.0.0.1.nip.io",
        ] {
            assert!(!is_loopback_host(h), "{h}");
        }
    }
}
