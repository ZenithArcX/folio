//! Minimal session authentication for the LIFE.SYS API.
//!
//! Clients authenticate with an `HttpOnly` cookie named `life_sys_session`
//! whose value is `<user_id>.<expiry_unix>.<hex_signature>`, where the
//! signature is `HMAC-SHA256(SESSION_SECRET, "<user_id>.<expiry_unix>")`.
//! The cookie is marked `HttpOnly` when it is issued, so page scripts cannot
//! read it; this module only verifies cookies the browser sends back.
//!
//! If `SESSION_SECRET` is unset or blank the service runs in single-user
//! development mode: every request is attributed to `default`. Configure the
//! secret in production to require a valid signed cookie.
//!
//! The HMAC/SHA-256 code is implemented locally so the auth path needs no
//! extra crates.

use std::sync::OnceLock;

use axum::http::{header, HeaderMap};
use chrono::Utc;

use crate::ingest::ApiError;

/// Cookie name used for the session token.
const SESSION_COOKIE_NAME: &str = "life_sys_session";

/// User attributed to requests when `SESSION_SECRET` is not configured.
const DEFAULT_USER_ID: &str = "default";

/// Resolves the authenticated user id for a request.
pub(crate) fn extract_user_id(headers: &HeaderMap) -> Result<String, ApiError> {
    let Some(secret) = session_secret() else {
        warn_single_user_mode();
        return Ok(DEFAULT_USER_ID.to_string());
    };

    let cookie = session_cookie(headers)
        .ok_or_else(|| ApiError::unauthorized("missing session cookie"))?;

    verify_session(cookie, &secret)
}

/// Reads `SESSION_SECRET`, treating blank values as absent.
fn session_secret() -> Option<Vec<u8>> {
    std::env::var("SESSION_SECRET")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(String::into_bytes)
}

/// Warns once (not per request) that the service is unauthenticated.
fn warn_single_user_mode() {
    static WARNED: OnceLock<()> = OnceLock::new();
    if WARNED.set(()).is_ok() {
        tracing::warn!(
            "SESSION_SECRET is not set; using single-user mode as `{DEFAULT_USER_ID}`"
        );
    }
}

/// Returns the raw value of the session cookie, if the request has one.
fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    for header_value in headers.get_all(header::COOKIE) {
        let Ok(raw) = header_value.to_str() else {
            continue;
        };

        for pair in raw.split(';') {
            let Some((name, value)) = pair.trim().split_once('=') else {
                continue;
            };

            if name.trim() == SESSION_COOKIE_NAME {
                let value = value.trim().trim_matches('"');
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
    }

    None
}

/// How long an issued session cookie stays valid.
const SESSION_TTL_SECS: i64 = 30 * 24 * 60 * 60;

/// Builds the `Set-Cookie` value for a freshly issued session cookie.
///
/// Returns `None` when `SESSION_SECRET` is unset: the service is then in
/// single-user mode and no cookie is needed to authenticate.
pub(crate) fn session_cookie_header(user_id: &str) -> Option<String> {
    let secret = session_secret()?;
    let expiry = Utc::now().timestamp() + SESSION_TTL_SECS;
    let payload = format!("{user_id}.{expiry}");
    let signature = encode_hex(&hmac_sha256(&secret, payload.as_bytes()));

    Some(format!(
        "{SESSION_COOKIE_NAME}={payload}.{signature}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECS}"
    ))
}

/// Builds the `Set-Cookie` value that deletes the session cookie.
pub(crate) fn clear_session_cookie_header() -> String {
    format!("{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
}

/// Lowercase hex encoding, the mirror of [`decode_hex`].
fn encode_hex(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push_str(&format!("{byte:02x}"));
    }

    encoded
}

/// Verifies the cookie signature and expiry, returning the user id.
fn verify_session(raw: &str, secret: &[u8]) -> Result<String, ApiError> {
    let Some((payload, signature)) = raw.rsplit_once('.') else {
        return Err(ApiError::unauthorized("malformed session cookie"));
    };
    let Some((user_id, expiry)) = payload.rsplit_once('.') else {
        return Err(ApiError::unauthorized("malformed session cookie"));
    };

    let user_id = user_id.trim();
    if user_id.is_empty() {
        return Err(ApiError::unauthorized("session cookie has no user id"));
    }

    let expiry = expiry
        .trim()
        .parse::<i64>()
        .map_err(|_| ApiError::unauthorized("session cookie has an invalid expiry"))?;
    if expiry <= Utc::now().timestamp() {
        return Err(ApiError::unauthorized("session expired"));
    }

    let provided = decode_hex(signature.trim())
        .ok_or_else(|| ApiError::unauthorized("session cookie has an invalid signature"))?;
    let expected = hmac_sha256(secret, payload.as_bytes());

    if !constant_time_eq(&provided, &expected) {
        return Err(ApiError::unauthorized("session cookie signature mismatch"));
    }

    Ok(user_id.to_string())
}

/// Decodes a hex string, returning `None` on odd length or invalid digits.
fn decode_hex(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.len() % 2 != 0 {
        return None;
    }

    let mut decoded = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let high = hex_value(pair[0])?;
        let low = hex_value(pair[1])?;
        decoded.push((high << 4) | low);
    }

    Some(decoded)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Compares two byte strings without leaking their position of divergence.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }

    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }

    difference == 0
}

/// HMAC-SHA256 over `message`, keyed by `key` (RFC 2104).
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&sha256(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }

    let mut inner = [0u8; 64];
    let mut outer = [0u8; 64];
    for index in 0..64 {
        inner[index] = block[index] ^ 0x36;
        outer[index] = block[index] ^ 0x5c;
    }

    let mut inner_input = Vec::with_capacity(64 + message.len());
    inner_input.extend_from_slice(&inner);
    inner_input.extend_from_slice(message);

    let mut outer_input = Vec::with_capacity(64 + 32);
    outer_input.extend_from_slice(&outer);
    outer_input.extend_from_slice(&sha256(&inner_input));

    sha256(&outer_input)
}

/// SHA-256 of `input` (FIPS 180-4).
fn sha256(input: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1,
        0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
        0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147,
        0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
        0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];

    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c,
        0x1f83d9ab, 0x5be0cd19,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);

    let mut padded = Vec::with_capacity(input.len() + 72);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut schedule = [0u32; 64];
        for (index, word) in chunk.chunks_exact(4).enumerate() {
            schedule[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let s0 = schedule[index - 15].rotate_right(7)
                ^ schedule[index - 15].rotate_right(18)
                ^ (schedule[index - 15] >> 3);
            let s1 = schedule[index - 2].rotate_right(17)
                ^ schedule[index - 2].rotate_right(19)
                ^ (schedule[index - 2] >> 10);
            schedule[index] = schedule[index - 16]
                .wrapping_add(s0)
                .wrapping_add(schedule[index - 7])
                .wrapping_add(s1);
        }

        let mut a = state[0];
        let mut b = state[1];
        let mut c = state[2];
        let mut d = state[3];
        let mut e = state[4];
        let mut f = state[5];
        let mut g = state[6];
        let mut h = state[7];

        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(schedule[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut digest = [0u8; 32];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }

    digest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn sha256_matches_known_answer() {
        assert_eq!(
            to_hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hmac_sha256_matches_rfc4231() {
        assert_eq!(
            to_hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn verifies_signed_session() {
        let secret = b"test-secret";
        let expiry = Utc::now().timestamp() + 60;
        let payload = format!("user-1.{expiry}");
        let signature = to_hex(&hmac_sha256(secret, payload.as_bytes()));
        let cookie = format!("{payload}.{signature}");

        assert_eq!(verify_session(&cookie, secret).unwrap(), "user-1");
    }
}
