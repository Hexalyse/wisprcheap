//! Small helpers: time, random ids, hashing.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use sha2::{Digest, Sha256};

pub fn now_s() -> i64 {
    Timestamp::now().as_second()
}

pub fn now_ms() -> u64 {
    Timestamp::now().as_millisecond().max(0) as u64
}

/// ISO UTC with milliseconds, like JavaScript's `toISOString()`.
pub fn iso_now() -> String {
    iso_ms(Timestamp::now())
}

/// ISO UTC with milliseconds (`2026-01-02T03:04:05.678Z`).
pub fn iso_ms(t: Timestamp) -> String {
    utc_format(t, "%Y-%m-%dT%H:%M:%S%.3fZ")
}

pub fn iso_from_s(ts: i64) -> String {
    Timestamp::from_second(ts).map(|t| utc_format(t, "%Y-%m-%d %H:%M UTC")).unwrap_or_default()
}

/// Formats an instant in UTC with `strftime` directives.
pub fn utc_format(t: Timestamp, format: &str) -> String {
    jiff::fmt::strtime::format(format, t).unwrap_or_default()
}

/// Parses an RFC 3339 timestamp such as `2026-01-02T03:04:05.678Z` or `2026-01-02T04:04:05+01:00`.
///
/// jiff also accepts Temporal extensions (omitted seconds, bracketed zone annotations); those are
/// rejected so stored timestamps keep the strict RFC 3339 shape clients send.
pub fn parse_rfc3339(s: &str) -> Option<Timestamp> {
    let b = s.as_bytes();
    if b.len() < 20 || b[13] != b':' || b[16] != b':' || s.contains('[') {
        return None;
    }
    s.parse().ok()
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).expect("the operating system's random generator failed");
    out
}

pub fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// `usr_…` / `dev_…` ids: prefix + 22 base64url characters (128 random bits).
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", b64(&random_bytes::<16>()))
}

pub fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

/// Pairing codes: 8 characters without ambiguous ones (0/O, 1/I/L).
pub const PAIRING_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

pub fn new_pairing_code() -> String {
    let mut out = String::with_capacity(8);
    let mut buf = random_bytes::<64>().into_iter();
    while out.len() < 8 {
        let b = buf.next().unwrap_or_else(|| random_bytes::<1>()[0]);
        // Rejection sampling: 31 symbols, keep bytes below 248 (8 × 31) to avoid bias.
        if b < 248 {
            out.push(PAIRING_ALPHABET[(b % 31) as usize] as char);
        }
    }
    out
}

/// Uppercase and drop spaces/dashes, as clients may type `abcd-2345`.
pub fn normalize_pairing_code(code: &str) -> String {
    code.chars().filter(|c| !c.is_whitespace() && *c != '-').collect::<String>().to_uppercase()
}

/// `ABCD-2345` for display.
pub fn format_pairing_code(code: &str) -> String {
    if code.len() == 8 { format!("{}-{}", &code[..4], &code[4..]) } else { code.to_string() }
}

/// Minimal URL query encoding (RFC 3986 unreserved characters kept).
pub fn url_encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
