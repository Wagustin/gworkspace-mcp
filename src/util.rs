//! Shared utility helpers (UTF-16 indexing/truncation, timestamps, Drive query escaping, randomness, URL segments).

use std::borrow::Cow;
use std::time::{SystemTime, UNIX_EPOCH};

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// Returns the length of `s` in UTF-16 code units, matching JavaScript `String.prototype.length`
/// and Google Docs API character indices.
pub fn u16len(s: &str) -> u32 {
    s.encode_utf16().count() as u32
}

/// Truncates `s` to at most `max_u16` UTF-16 code units without splitting any Unicode
/// scalar value (so UTF-16 surrogate pairs are never split).
pub fn truncate_utf16(s: &str, max_u16: usize) -> &str {
    let mut count = 0usize;
    for (idx, ch) in s.char_indices() {
        let width = ch.len_utf16();
        if count + width > max_u16 {
            return &s[..idx];
        }
        count += width;
    }
    s
}

/// Normalizes CRLF (`\r\n`) and standalone CR (`\r`) line endings to LF (`\n`).
pub fn normalize_line_endings(s: &str) -> Cow<'_, str> {
    if s.contains('\r') {
        Cow::Owned(s.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(s)
    }
}

/// Converts days since 1970-01-01 (Unix epoch) to proleptic Gregorian `(year, month, day)`.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

/// Formats a UTC timestamp given as whole Unix seconds and milliseconds (`0..1000`)
/// as `YYYY-MM-DDTHH:MM:SS.mmmZ`, matching JavaScript `Date.prototype.toISOString()`.
pub fn format_utc_iso_millis(unix_secs: i64, millis: u32) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    let ms = millis % 1_000;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{ms:03}Z")
}

/// Returns the current UTC timestamp formatted as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn iso_now_millis() -> String {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(dur) => format_utc_iso_millis(dur.as_secs() as i64, dur.subsec_millis()),
        Err(err) => {
            let dur = err.duration();
            let total_secs = dur.as_secs() as i64;
            let sub_nanos = dur.subsec_nanos();
            let (secs, millis) = if sub_nanos == 0 {
                (-total_secs, 0)
            } else {
                (-total_secs - 1, (1_000_000_000 - sub_nanos) / 1_000_000)
            };
            format_utc_iso_millis(secs, millis)
        }
    }
}

/// Escapes a string for safe interpolation into Google Drive API query strings.
/// Backslashes are escaped first, then single quotes.
pub fn escape_drive_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            _ => out.push(ch),
        }
    }
    out
}

/// Generates `num_bytes` cryptographically random bytes encoded as `2 * num_bytes`
/// lowercase hexadecimal characters.
pub fn rand_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    if num_bytes > 0 {
        getrandom::getrandom(&mut buf).expect("OS CSPRNG unavailable");
    }
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        out.push(HEX_LOWER[(b >> 4) as usize] as char);
        out.push(HEX_LOWER[(b & 0x0f) as usize] as char);
    }
    out
}

/// Generates a random RFC 4122 version-4 UUID in lowercase hyphenated form.
pub fn uuid_v4() -> String {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).expect("OS CSPRNG unavailable");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(36);
    for (i, byte) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push(HEX_LOWER[(byte >> 4) as usize] as char);
        out.push(HEX_LOWER[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Validates that a resource ID used in a URL path segment is non-empty and not
/// a dot-segment (`"."` or `".."`), preventing URL path normalization traversal.
pub fn validate_resource_id<'a>(field: &str, value: &'a str) -> crate::error::Result<&'a str> {
    if value.is_empty() || value == "." || value == ".." {
        return Err(crate::error::Error::User(format!(
            "{field} must not be empty, \".\", or \"..\"."
        )));
    }
    Ok(value)
}

/// Percent-encodes a single URL path segment according to RFC 3986 unreserved characters
/// (`A-Z`, `a-z`, `0-9`, `-`, `_`, `.`, `~`).
pub fn seg(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(b >> 4) as usize] as char);
            out.push(HEX_UPPER[(b & 0x0f) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn u16len_handles_ascii_accents_cjk_and_surrogates() {
        assert_eq!(u16len(""), 0);
        assert_eq!(u16len("hello"), 5);
        assert_eq!(u16len("café"), 4);
        assert_eq!(u16len("日本語"), 3);
        assert_eq!(u16len("😀"), 2);
        assert_eq!(u16len("a😀é日b"), 6);
    }

    #[test]
    fn truncate_utf16_never_splits_surrogate_pair() {
        let s = "a😀b";
        assert_eq!(truncate_utf16(s, 0), "");
        assert_eq!(truncate_utf16(s, 1), "a");
        // Limit of 2 cannot fit the 2-unit emoji after 'a' (total would be 3), so stops before emoji.
        assert_eq!(truncate_utf16(s, 2), "a");
        assert_eq!(truncate_utf16(s, 3), "a😀");
        assert_eq!(truncate_utf16(s, 4), "a😀b");
        assert_eq!(truncate_utf16(s, 100), "a😀b");

        let cjk_accents = "café日本語😀";
        assert_eq!(truncate_utf16(cjk_accents, 7), "café日本語");
        assert_eq!(truncate_utf16(cjk_accents, 8), "café日本語");
        assert_eq!(truncate_utf16(cjk_accents, 9), "café日本語😀");
    }

    #[test]
    fn format_utc_iso_millis_matches_known_dates() {
        assert_eq!(format_utc_iso_millis(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_utc_iso_millis(951_782_400, 42),
            "2000-02-29T00:00:00.042Z"
        );
        assert_eq!(
            format_utc_iso_millis(951_868_799, 999),
            "2000-02-29T23:59:59.999Z"
        );
        assert_eq!(
            format_utc_iso_millis(951_868_800, 0),
            "2000-03-01T00:00:00.000Z"
        );
        assert_eq!(
            format_utc_iso_millis(1_704_067_200, 123),
            "2024-01-01T00:00:00.123Z"
        );
        assert_eq!(format_utc_iso_millis(-1, 500), "1969-12-31T23:59:59.500Z");
    }

    #[test]
    fn iso_now_millis_has_expected_shape() {
        let now = iso_now_millis();
        assert_eq!(now.len(), 24);
        assert!(now.ends_with('Z'));
        assert_eq!(&now[4..5], "-");
        assert_eq!(&now[7..8], "-");
        assert_eq!(&now[10..11], "T");
        assert_eq!(&now[13..14], ":");
        assert_eq!(&now[16..17], ":");
        assert_eq!(&now[19..20], ".");
    }

    #[test]
    fn escape_drive_query_escapes_backslashes_then_quotes() {
        assert_eq!(escape_drive_query("plain"), "plain");
        assert_eq!(escape_drive_query("it's"), "it\\'s");
        assert_eq!(escape_drive_query(r"a\b"), r"a\\b");
        assert_eq!(escape_drive_query(r"a\'b"), r"a\\\'b");
    }

    #[test]
    fn rand_hex_and_uuid_v4_formats() {
        assert_eq!(rand_hex(0), "");
        let h = rand_hex(16);
        assert_eq!(h.len(), 32);
        assert!(h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(rand_hex(16), rand_hex(16));

        let u = uuid_v4();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[8..9], "-");
        assert_eq!(&u[13..14], "-");
        assert_eq!(&u[14..15], "4");
        assert_eq!(&u[18..19], "-");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"));
        assert_eq!(&u[23..24], "-");
    }

    #[test]
    fn seg_percent_encodes_reserved_and_utf8() {
        assert_eq!(seg("primary"), "primary");
        assert_eq!(seg("abc-123_XYZ.~"), "abc-123_XYZ.~");
        assert_eq!(seg("alice@example.com"), "alice%40example.com");
        assert_eq!(seg("a/b?c#d%e f"), "a%2Fb%3Fc%23d%25e%20f");
        assert_eq!(seg("café"), "caf%C3%A9");
    }

    #[test]
    fn validate_resource_id_rejects_empty_and_dot_segments() {
        assert_eq!(validate_resource_id("eventId", "evt_1").unwrap(), "evt_1");
        assert_eq!(validate_resource_id("calendarId", "a.b").unwrap(), "a.b");
        for bad in ["", ".", ".."] {
            let err = validate_resource_id("eventId", bad).unwrap_err();
            assert!(matches!(err, crate::error::Error::User(_)));
        }
    }

    #[test]
    fn normalize_line_endings_converts_crlf_and_cr_to_lf() {
        assert_eq!(normalize_line_endings("plain\ntext"), "plain\ntext");
        assert_eq!(normalize_line_endings("A\r\nB\rC"), "A\nB\nC");
        assert_eq!(normalize_line_endings("\r\n\r"), "\n\n");
    }
}
