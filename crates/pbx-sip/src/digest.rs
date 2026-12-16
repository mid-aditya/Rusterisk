//! SIP Digest authentication (RFC 3261 §22, RFC 2617) for `MD5`, `SHA-256`
//! and `SHA-512-256`.

use pbx_core::{Auth, AuthScheme};
use sha2::Digest as _;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestChallenge {
    pub realm: String,
    pub nonce: String,
    pub algorithm: String,
    pub qop: Option<String>,
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestCredentials {
    pub username: String,
    pub realm: String,
    pub nonce: String,
    pub uri: String,
    pub response: String,
    pub algorithm: Option<String>,
    pub qop: Option<String>,
    pub nc: Option<String>,
    pub cnonce: Option<String>,
    pub opaque: Option<String>,
}

pub fn effective_realm(auth: &Auth) -> &str {
    if auth.realm.trim().is_empty() || auth.realm == "*" {
        "rusterisk"
    } else {
        auth.realm.as_str()
    }
}

pub fn challenge_value(realm: &str, nonce: &str, scheme: AuthScheme) -> String {
    format!(
        "Digest realm=\"{}\", nonce=\"{}\", algorithm={}, qop=\"auth\"",
        realm,
        nonce,
        scheme.as_str()
    )
}

fn digest_body(header: &str) -> Option<&str> {
    let trimmed = header.trim();
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let scheme = parts.next()?;
    if !scheme.eq_ignore_ascii_case("Digest") {
        return None;
    }
    let rest = parts.next()?.trim_start();
    (!rest.is_empty()).then_some(rest)
}

fn parse_params(input: &str) -> Vec<(String, String)> {
    let mut params = Vec::new();
    let mut chars = input.chars().peekable();
    loop {
        while matches!(chars.peek(), Some(c) if c.is_whitespace() || *c == ',') {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' || c == ',' {
                break;
            }
            key.push(c);
            chars.next();
        }
        let key = key.trim().to_ascii_lowercase();
        match chars.peek() {
            Some('=') => {
                chars.next();
            }
            Some(',') => {
                chars.next();
                if !key.is_empty() {
                    params.push((key, String::new()));
                }
                continue;
            }
            None => {
                if !key.is_empty() {
                    params.push((key, String::new()));
                }
                break;
            }
            _ => {}
        }
        while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
            chars.next();
        }
        let mut value = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            let mut escaped = false;
            for c in chars.by_ref() {
                if escaped {
                    value.push(c);
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    break;
                } else {
                    value.push(c);
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == ',' {
                    break;
                }
                value.push(c);
                chars.next();
            }
            value = value.trim().to_string();
        }
        if !key.is_empty() {
            params.push((key, value));
        }
        while matches!(chars.peek(), Some(c) if c.is_whitespace() || *c == ',') {
            chars.next();
        }
    }
    params
}

fn param(params: &[(String, String)], name: &str) -> Option<String> {
    params
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
}

pub fn parse_challenge(header: &str) -> Option<DigestChallenge> {
    let body = digest_body(header)?;
    let params = parse_params(body);
    let realm = param(&params, "realm")?;
    let nonce = param(&params, "nonce")?;
    let algorithm = param(&params, "algorithm").unwrap_or_else(|| "MD5".to_string());
    let qop = param(&params, "qop");
    let stale = param(&params, "stale").is_some_and(|value| value.eq_ignore_ascii_case("true"));
    Some(DigestChallenge {
        realm,
        nonce,
        algorithm,
        qop,
        stale,
    })
}

pub fn parse_authorization(header: &str) -> Option<DigestCredentials> {
    let body = digest_body(header)?;
    let params = parse_params(body);
    let username = param(&params, "username")?;
    Some(DigestCredentials {
        username,
        realm: param(&params, "realm")?,
        nonce: param(&params, "nonce")?,
        uri: param(&params, "uri")?,
        response: param(&params, "response")?,
        algorithm: param(&params, "algorithm"),
        qop: param(&params, "qop"),
        nc: param(&params, "nc"),
        cnonce: param(&params, "cnonce"),
        opaque: param(&params, "opaque"),
    })
}

fn hash_hex(scheme: AuthScheme, input: &str) -> String {
    match scheme {
        AuthScheme::Md5 => hex::encode(md5::Md5::digest(input.as_bytes())),
        AuthScheme::Sha256 => hex::encode(sha2::Sha256::digest(input.as_bytes())),
        AuthScheme::Sha512_256 => hex::encode(sha2::Sha512_256::digest(input.as_bytes())),
    }
}

fn constant_time_eq_ignore_ascii_case(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a.to_ascii_lowercase() ^ b.to_ascii_lowercase();
    }
    diff == 0
}

pub fn verify_digest(
    auth: &Auth,
    cred: &DigestCredentials,
    method: &str,
    request_uri: &str,
) -> bool {
    let realm = effective_realm(auth);
    if cred.username != auth.username {
        return false;
    }
    if cred.realm != realm {
        return false;
    }
    if cred.uri.trim() != request_uri.trim() {
        return false;
    }
    match cred.algorithm.as_deref() {
        Some(token) => match AuthScheme::from_token(token) {
            Some(scheme) if scheme == auth.scheme => {}
            _ => return false,
        },
        None => {
            if auth.scheme != AuthScheme::Md5 {
                return false;
            }
        }
    }

    let ha1 = hash_hex(
        auth.scheme,
        &format!("{}:{}:{}", cred.username, realm, auth.password),
    );
    let ha2 = hash_hex(
        auth.scheme,
        &format!("{}:{}", method.to_ascii_uppercase(), cred.uri),
    );
    let expected = match cred.qop.as_deref() {
        Some(qop) if qop.eq_ignore_ascii_case("auth") => {
            let Some(nc) = cred.nc.as_deref() else {
                return false;
            };
            let Some(cnonce) = cred.cnonce.as_deref() else {
                return false;
            };
            hash_hex(
                auth.scheme,
                &format!("{}:{}:{}:{}:{}:{}", ha1, cred.nonce, nc, cnonce, qop, ha2),
            )
        }
        Some(_) => return false,
        None => hash_hex(auth.scheme, &format!("{}:{}:{}", ha1, cred.nonce, ha2)),
    };
    constant_time_eq_ignore_ascii_case(expected.as_bytes(), cred.response.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc2617_challenge_and_credentials() {
        let cred = parse_authorization(
            "Digest username=\"Mufasa\", realm=\"testrealm@host.com\", \
             nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", \
             uri=\"/dir/index.html\", qop=auth, nc=00000001, \
             cnonce=\"0a4f113b\", response=\"6629fae49393a05397450978507c4ef1\", \
             opaque=\"5ccc069c403ebaf9f0171e9517f40e41\", algorithm=MD5",
        )
        .expect("parse credentials");
        assert_eq!(cred.username, "Mufasa");
        assert_eq!(cred.qop.as_deref(), Some("auth"));
        assert_eq!(cred.algorithm.as_deref(), Some("MD5"));

        let challenge = parse_challenge(
            "Digest realm=\"testrealm@host.com\", nonce=\"abc\", algorithm=SHA-256, qop=\"auth\", stale=true",
        )
        .expect("parse challenge");
        assert_eq!(challenge.realm, "testrealm@host.com");
        assert_eq!(challenge.algorithm, "SHA-256");
        assert!(challenge.stale);
    }

    #[test]
    fn rfc2617_md5_vector_verifies_and_mutations_fail() {
        let auth = Auth::new("a1", "Mufasa", "Circle Of Life").with_realm("testrealm@host.com");
        let cred = parse_authorization(
            "Digest username=\"Mufasa\", realm=\"testrealm@host.com\", \
             nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", \
             uri=\"/dir/index.html\", qop=auth, nc=00000001, \
             cnonce=\"0a4f113b\", response=\"6629fae49393a05397450978507c4ef1\", \
             algorithm=MD5",
        )
        .unwrap();
        assert!(verify_digest(&auth, &cred, "GET", "/dir/index.html"));
        assert!(!verify_digest(&auth, &cred, "INVITE", "/dir/index.html"));
        assert!(!verify_digest(&auth, &cred, "GET", "/other"));

        let wrong_password = Auth::new("a1", "Mufasa", "wrong").with_realm("testrealm@host.com");
        assert!(!verify_digest(
            &wrong_password,
            &cred,
            "GET",
            "/dir/index.html"
        ));
    }

    #[test]
    fn sha256_and_sha512_256_use_selected_hash() {
        let cred_md5 = parse_authorization(
            "Digest username=\"alice\", realm=\"pbx.local\", nonce=\"n1\", \
             uri=\"sip:pbx.local\", response=\"bad\", algorithm=MD5",
        )
        .unwrap();

        for (scheme, algorithm) in [
            (AuthScheme::Sha256, "SHA-256"),
            (AuthScheme::Sha512_256, "SHA-512-256"),
        ] {
            let auth = Auth::new("a1", "alice", "secret")
                .with_realm("pbx.local")
                .with_scheme(scheme);
            let ha1 = hash_hex(scheme, "alice:pbx.local:secret");
            let ha2 = hash_hex(scheme, "REGISTER:sip:pbx.local");
            let response = hash_hex(scheme, &format!("{ha1}:n1:{ha2}"));
            let header = format!(
                "Digest username=\"alice\", realm=\"pbx.local\", nonce=\"n1\", \
                 uri=\"sip:pbx.local\", response=\"{}\", algorithm={}",
                response, algorithm
            );
            let cred = parse_authorization(&header).unwrap();
            assert!(verify_digest(&auth, &cred, "REGISTER", "sip:pbx.local"));
            assert!(!verify_digest(
                &auth,
                &cred_md5,
                "REGISTER",
                "sip:pbx.local"
            ));
        }
    }
}
