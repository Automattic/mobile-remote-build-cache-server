//! HTTP Basic authentication with `read` and `readwrite` roles.
//!
//! Every user authenticates with a long random access token sent as the Basic
//! password. The users file stores the token's SHA-256. Because tokens are
//! random (see [`generate_token`]), guessing one is infeasible and a fast hash
//! is enough: there is no slow password hash, no verification cache, and no
//! per-client throttle to protect one.
//!
//! Nothing here logs credentials or the `Authorization` header.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, RwLock};

use sha2::{Digest, Sha256};

use crate::config::{Access, Config};
use crate::metrics::Metrics;

/// Random bytes in a generated token (hex-encoded, so twice as many characters).
const TOKEN_BYTES: usize = 32;
/// Shortest token `hash-token` accepts: 128 bits as hex.
pub const MIN_TOKEN_LEN: usize = 32;

/// A new random access token.
pub fn generate_token() -> Result<String, String> {
    crate::random_hex(TOKEN_BYTES).map_err(|e| format!("cannot get random bytes: {e}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Read,
    ReadWrite,
}

impl Role {
    pub fn allows(self, needed: Role) -> bool {
        self == Role::ReadWrite || needed == Role::Read
    }
}

fn anonymous_allows(level: Access, needed: Role) -> bool {
    match level {
        Access::None => false,
        Access::Read => needed == Role::Read,
        Access::ReadWrite => true,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Allowed; carries the username unless the request was anonymous.
    Allow(Option<Arc<str>>),
    /// Missing, malformed or wrong credentials: `401`.
    Unauthorized,
    /// Valid credentials, insufficient role: `403`.
    Forbidden,
}

#[derive(Debug)]
struct User {
    name: Arc<str>,
    role: Role,
    digest: [u8; 32],
}

type Users = HashMap<String, User>;

fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// Lowercase hex SHA-256 of a token, as stored in the users file.
pub fn hash_token(token: &[u8]) -> String {
    crate::to_hex(&sha256(token))
}

fn parse_digest(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// Compares two digests without an early exit on the first differing byte.
fn digest_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Parses the users file: one `username:role:sha256-hex` per line. Blank lines
/// and lines starting with `#` are ignored.
fn parse_users(text: &str) -> Result<Users, String> {
    let mut users = Users::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Never echo the line itself: it contains a token hash.
        let at = format!("users file line {}", i + 1);
        let mut parts = line.splitn(3, ':');
        let (Some(name), Some(role), Some(hash)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(format!("{at}: expected username:role:sha256-of-token"));
        };
        if name.is_empty() {
            return Err(format!("{at}: empty username"));
        }
        let role = match role {
            "read" => Role::Read,
            "readwrite" => Role::ReadWrite,
            _ => return Err(format!("{at}: role must be read or readwrite")),
        };
        let digest = parse_digest(hash).ok_or_else(|| {
            format!("{at}: expected a SHA-256 as 64 lowercase hex characters (see hash-password)")
        })?;
        let user = User {
            name: Arc::from(name),
            role,
            digest,
        };
        if users.insert(name.to_string(), user).is_some() {
            return Err(format!("{at}: duplicate username {name:?}"));
        }
    }
    Ok(users)
}

/// Number of users in a users file's text; validates it like the server does.
pub fn count_users(text: &str) -> Result<usize, String> {
    parse_users(text).map(|u| u.len())
}

/// Decodes standard base64 (RFC 4648 alphabet, padding optional).
pub fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    let unpadded_len = input.iter().rposition(|b| *b != b'=').map_or(0, |i| i + 1);
    let (data, padding) = input.split_at(unpadded_len);
    if padding.len() > 2
        || (!padding.is_empty() && !input.len().is_multiple_of(4))
        || data.len() % 4 == 1
    {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &b in data {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    // Leftover bits must be zero, so each value has exactly one encoding.
    (acc == 0).then_some(out)
}

/// Parses an `Authorization: Basic …` header value into username and password.
pub fn parse_basic(header: &[u8]) -> Option<(String, Vec<u8>)> {
    let split = header.iter().position(|b| *b == b' ')?;
    let (scheme, rest) = header.split_at(split);
    if !scheme.eq_ignore_ascii_case(b"basic") {
        return None;
    }
    let decoded = base64_decode(rest.trim_ascii())?;
    let colon = decoded.iter().position(|b| *b == b':')?;
    let username = String::from_utf8(decoded[..colon].to_vec()).ok()?;
    Some((username, decoded[colon + 1..].to_vec()))
}

pub struct Auth {
    users_file: Option<PathBuf>,
    users: RwLock<Arc<Users>>,
    anonymous: Access,
}

fn load_users(path: &PathBuf) -> Result<Users, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read users file {}: {e}", path.display()))?;
    parse_users(&text)
}

impl Auth {
    pub fn new(cfg: &Config) -> Result<Auth, String> {
        let users = match &cfg.users_file {
            Some(path) => load_users(path)?,
            None => Users::new(),
        };
        Ok(Auth {
            users_file: cfg.users_file.clone(),
            users: RwLock::new(Arc::new(users)),
            anonymous: cfg.anonymous_access,
        })
    }

    fn users(&self) -> Arc<Users> {
        self.users.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn user_count(&self) -> usize {
        self.users().len()
    }

    /// Re-reads the users file (SIGHUP). On error the current users stay in
    /// effect. On success removed users and changed tokens stop working at once.
    pub fn reload(&self) -> Result<usize, String> {
        let Some(path) = &self.users_file else {
            return Ok(0);
        };
        let users = load_users(path)?;
        let count = users.len();
        *self.users.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(users);
        Ok(count)
    }

    /// Decides whether a request may proceed. `header` is the raw
    /// `Authorization` value.
    pub fn check(&self, header: Option<&[u8]>, needed: Role, metrics: &Metrics) -> Decision {
        let fail = || {
            metrics.auth_failures.fetch_add(1, Relaxed);
            Decision::Unauthorized
        };
        let Some(header) = header else {
            if anonymous_allows(self.anonymous, needed) {
                return Decision::Allow(None);
            }
            return fail();
        };
        // Credentials that are present must be right, even when anonymous
        // access would have been enough: this surfaces a misconfigured token.
        let Some((username, token)) = parse_basic(header) else {
            return fail();
        };
        let users = self.users();
        let Some(user) = users.get(&username) else {
            return fail();
        };
        if !digest_eq(&sha256(&token), &user.digest) {
            return fail();
        }
        if user.role.allows(needed) {
            Decision::Allow(Some(user.name.clone()))
        } else {
            Decision::Forbidden
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64() {
        assert_eq!(base64_decode(b"").unwrap(), b"");
        assert_eq!(base64_decode(b"Zg==").unwrap(), b"f");
        assert_eq!(base64_decode(b"Zm8=").unwrap(), b"fo");
        assert_eq!(base64_decode(b"Zm9v").unwrap(), b"foo");
        assert_eq!(base64_decode(b"Zm9vYg==").unwrap(), b"foob");
        assert_eq!(base64_decode(b"Zm9vYmE=").unwrap(), b"fooba");
        assert_eq!(base64_decode(b"Zm9vYmFy").unwrap(), b"foobar");
        assert_eq!(base64_decode(b"Zg").unwrap(), b"f");
        assert_eq!(base64_decode(b"+/+/").unwrap(), [0xfb, 0xff, 0xbf]);
        assert_eq!(base64_decode(b"Z"), None);
        assert_eq!(base64_decode(b"Zm9v="), None);
        assert_eq!(base64_decode(b"Zg==="), None);
        assert_eq!(base64_decode(b"Zh=="), None, "non-canonical trailing bits");
        assert_eq!(base64_decode(b"Zm 9v"), None);
        assert_eq!(base64_decode(b"Zm9v\n"), None);
        assert_eq!(
            base64_decode(b"Zm-_"),
            None,
            "URL-safe alphabet is not accepted"
        );
        assert_eq!(base64_decode(b"=Zm9"), None);
    }

    #[test]
    fn basic_header() {
        // "ci-user:s3cret"
        assert_eq!(
            parse_basic(b"Basic Y2ktdXNlcjpzM2NyZXQ="),
            Some(("ci-user".to_string(), b"s3cret".to_vec()))
        );
        assert_eq!(
            parse_basic(b"basic   Y2ktdXNlcjpzM2NyZXQ=  "),
            Some(("ci-user".to_string(), b"s3cret".to_vec()))
        );
        // "user:pa:ss" — only the first colon separates.
        assert_eq!(
            parse_basic(b"Basic dXNlcjpwYTpzcw=="),
            Some(("user".to_string(), b"pa:ss".to_vec()))
        );
        // "user:" — empty password is a syntactically valid pair.
        assert_eq!(
            parse_basic(b"Basic dXNlcjo="),
            Some(("user".to_string(), vec![]))
        );
        assert_eq!(parse_basic(b"Basic dXNlcg=="), None, "no colon");
        assert_eq!(parse_basic(b"Bearer abc"), None);
        assert_eq!(parse_basic(b"Basic"), None);
        assert_eq!(parse_basic(b"Basic !!!"), None);
        assert_eq!(parse_basic(b""), None);
        // Username that is not UTF-8.
        assert_eq!(parse_basic(b"Basic /zpw"), None);
    }

    #[test]
    fn roles() {
        assert!(Role::Read.allows(Role::Read));
        assert!(!Role::Read.allows(Role::ReadWrite));
        assert!(Role::ReadWrite.allows(Role::Read));
        assert!(Role::ReadWrite.allows(Role::ReadWrite));
        assert!(!anonymous_allows(Access::None, Role::Read));
        assert!(anonymous_allows(Access::Read, Role::Read));
        assert!(!anonymous_allows(Access::Read, Role::ReadWrite));
        assert!(anonymous_allows(Access::ReadWrite, Role::ReadWrite));
    }

    #[test]
    fn generated_tokens() {
        let a = generate_token().unwrap();
        assert_eq!(a.len(), 2 * TOKEN_BYTES);
        assert!(a.len() >= MIN_TOKEN_LEN);
        assert_ne!(a, generate_token().unwrap());
    }

    #[test]
    fn token_hash() {
        // SHA-256("abc"), FIPS 180-2 test vector.
        assert_eq!(
            hash_token(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let h = hash_token(b"abc");
        assert_eq!(parse_digest(&h), Some(sha256(b"abc")));
        assert_eq!(parse_digest(&h.to_uppercase()), None);
        assert_eq!(parse_digest(&h[..63]), None);
        assert!(digest_eq(&sha256(b"a"), &sha256(b"a")));
        assert!(!digest_eq(&sha256(b"a"), &sha256(b"b")));
    }

    #[test]
    fn users_file() {
        let h = hash_token(b"token");
        let text = format!("# comment\n\nci-user:readwrite:{h}\ndeveloper:read:{h}\n");
        let users = parse_users(&text).unwrap();
        assert_eq!(users.len(), 2);
        assert_eq!(users["ci-user"].role, Role::ReadWrite);
        assert_eq!(users["developer"].role, Role::Read);

        assert!(parse_users("ci-user:readwrite").is_err());
        assert!(parse_users(&format!("ci-user:admin:{h}")).is_err());
        assert!(parse_users(&format!(":read:{h}")).is_err());
        assert!(parse_users("ci-user:read:plaintext").is_err());
        assert!(parse_users(&format!("a:read:{h}\na:read:{h}")).is_err());
        // Earlier formats are refused: argon2id, and the old node's salt:hash.
        assert!(
            parse_users("a:read:$argon2id$v=19$m=64,t=1,p=1$c2FsdHNhbHQ$aGFzaGhhc2hoYXNoaGFzaA")
                .is_err()
        );
        assert!(parse_users("a:read:c29tZXNhbHQ=:c29tZWhhc2g=").is_err());
        // Errors point at the line but never repeat the hash.
        let err = parse_users(&format!("ok:read:{h}\nbad:nope:{h}")).unwrap_err();
        assert!(err.contains("line 2") && !err.contains(&h), "{err}");
    }
}
