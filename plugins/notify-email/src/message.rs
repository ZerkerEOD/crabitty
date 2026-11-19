//! The message (RFC 5322 with MIME, RFC 2045 to 2047):
//!
//! ```text
//! Date: Tue, 17 Nov 2026 07:31:00 +0000
//! From: <from>
//! To: <to>, <to>
//! Subject: =?UTF-8?B?...?=
//! Message-ID: <hex@from-domain>
//! Auto-Submitted: auto-generated
//! X-<Brand>-Event-Id: <event id>
//! MIME-Version: 1.0
//! Content-Type: multipart/alternative; boundary="=_<hex>"
//!
//! text/plain part, base64; text/html part (the text in an escaped <pre>), base64
//! ```
//!
//! Header injection is impossible by construction: addresses are checked
//! by [`crate::options`] (no CR, LF, spaces or brackets); the subject, the
//! only header with event text, is always an RFC 2047 encoded word in
//! base64, whose alphabet has no line end; the event id appears only when
//! it is 1 to 64 letters and digits. Bodies are base64, so no line of
//! event text can end the DATA phase or a MIME part, and the boundary
//! (`=_` is not in base64's alphabet) can never occur in them.
//!
//! The text is untrusted (spec 12.1): control and bidi characters are
//! removed, every `scheme://` is broken by a zero-width space so mail
//! clients form no links, and the HTML part escapes `& < > " '`.

use sha2::{Digest, Sha256};

use crate::b64;
use crate::options::Config;

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Untrusted text with control and bidi characters removed (tab to space,
/// line ends to `\n`), links broken, at most `max_chars` characters.
pub fn clean(s: &str, max_chars: usize) -> String {
    let s = s
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace("://", ":\u{200B}//");
    let mut out = String::new();
    for (n, c) in s
        .chars()
        .map(|c| if c == '\t' { ' ' } else { c })
        .filter(|&c| c == '\n' || !(c.is_control() || is_bidi_control(c)))
        .enumerate()
    {
        if n == max_chars {
            out.pop();
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}

/// The subject: the text's first non-empty line, at most 150 characters.
pub fn subject_of(text: &str) -> String {
    clean(text, 8192)
        .split('\n')
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| clean(l, 150))
        .unwrap_or_else(|| "Notification".into())
}

/// An unstructured header value as RFC 2047 encoded words (`B`, UTF-8),
/// folded so no line is longer than 78 characters. Each word encodes at
/// most 45 bytes of whole characters (60 characters of base64).
pub fn encoded_words(value: &str) -> String {
    let mut words = Vec::new();
    let mut chunk = String::new();
    for c in value.chars() {
        if chunk.len() + c.len_utf8() > 45 {
            words.push(format!("=?UTF-8?B?{}?=", b64::encode(chunk.as_bytes())));
            chunk.clear();
        }
        chunk.push(c);
    }
    if !chunk.is_empty() || words.is_empty() {
        words.push(format!("=?UTF-8?B?{}?=", b64::encode(chunk.as_bytes())));
    }
    words.join("\r\n ")
}

/// HTML text: `& < > " '` escaped.
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// RFC 5322 `date-time` in UTC for Unix seconds.
pub fn rfc5322_date(unix_s: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = unix_s / 86_400;
    let secs = unix_s % 86_400;
    // Civil date from days since 1970-01-01 (H. Hinnant, "chrono-Compatible
    // Low-Level Date Algorithms", days_from_civil's inverse).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} +0000",
        DAYS[(days % 7) as usize],
        d,
        MONTHS[(m - 1) as usize],
        y,
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The event id when it is safe in a header: 1 to 64 ASCII letters and
/// digits (a ULID is 26).
pub fn header_safe_id(id: &str) -> Option<&str> {
    (!id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then_some(id)
}

/// Builds the message for one delivery. `channel` and `event_id` make the
/// Message-ID and the boundary (the same on every attempt, so a receiving
/// system can drop a repeat).
pub fn compose(c: &Config, event_id: &str, channel: &str, text: &str, now_s: u64) -> Vec<u8> {
    let seed = Sha256::digest(format!("{event_id}\0{channel}").as_bytes());
    let tag = hex(&seed[..16]);
    let domain = c.from.rsplit_once('@').map_or("localhost", |(_, d)| d);
    let boundary = format!("=_{tag}");
    let body_text = clean(text, 16 * 1024);
    let html = format!(
        "<!DOCTYPE html>\r\n<html><head><meta charset=\"utf-8\"></head><body><pre>{}</pre></body></html>\r\n",
        html_escape(&body_text)
    );
    let mut plain = body_text.replace('\n', "\r\n");
    plain.push_str("\r\n");

    let mut m = String::new();
    m.push_str(&format!("Date: {}\r\n", rfc5322_date(now_s)));
    m.push_str(&format!("From: <{}>\r\n", c.from));
    let to: Vec<String> = c.to.iter().map(|a| format!("<{a}>")).collect();
    m.push_str(&format!("To: {}\r\n", to.join(",\r\n ")));
    m.push_str(&format!(
        "Subject: {}\r\n",
        encoded_words(&subject_of(text))
    ));
    m.push_str(&format!("Message-ID: <{tag}@{domain}>\r\n"));
    // RFC 3834: automatic responders must not answer it.
    m.push_str("Auto-Submitted: auto-generated\r\n");
    if let Some(id) = header_safe_id(event_id) {
        m.push_str(&format!(
            "X-{}-Event-Id: {id}\r\n",
            crabitty_brand::PROTOCOL_HEADER_PREFIX
        ));
    }
    m.push_str("MIME-Version: 1.0\r\n");
    m.push_str(&format!(
        "Content-Type: multipart/alternative; boundary=\"{boundary}\"\r\n\r\n"
    ));
    for (ty, body) in [("text/plain", plain.as_str()), ("text/html", html.as_str())] {
        m.push_str(&format!(
            "--{boundary}\r\nContent-Type: {ty}; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n"
        ));
        m.push_str(&b64::encode_lines(body.as_bytes()));
    }
    m.push_str(&format!("--{boundary}--\r\n"));
    m.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::parse(r#"{"host":"h","from":"alerts@example.org","to":["a@x.org","b@y.org"]}"#)
            .unwrap()
    }

    #[test]
    fn dates() {
        assert_eq!(rfc5322_date(0), "Thu, 01 Jan 1970 00:00:00 +0000");
        assert_eq!(rfc5322_date(951_782_400), "Tue, 29 Feb 2000 00:00:00 +0000");
        assert_eq!(
            rfc5322_date(1_763_364_660),
            "Mon, 17 Nov 2025 07:31:00 +0000"
        );
        assert_eq!(
            rfc5322_date(4_102_444_799),
            "Thu, 31 Dec 2099 23:59:59 +0000"
        );
    }

    #[test]
    fn encoded_words_round_trip_and_fold() {
        let s = "Déploiement terminé ✓ ".repeat(8);
        let e = encoded_words(&s);
        assert!(e.split("\r\n").all(|l| l.len() <= 78), "{e}");
        let back: String = e
            .split("\r\n ")
            .map(|w| {
                let inner = w
                    .strip_prefix("=?UTF-8?B?")
                    .unwrap()
                    .strip_suffix("?=")
                    .unwrap();
                String::from_utf8(b64::decode(inner).unwrap()).unwrap()
            })
            .collect();
        assert_eq!(back, s);
        assert_eq!(encoded_words(""), "=?UTF-8?B??=");
    }

    #[test]
    fn hostile_text_cannot_add_headers_or_end_data() {
        let text = "Subject: x\r\nBcc: victim@evil\r\n\r\n.\r\nQUIT\r\n<script>alert(1)</script> https://evil.example \u{202e}";
        let m =
            String::from_utf8(compose(&cfg(), "01JD3K7Q8W2N5X0V6B9C4M1R7T", "c", text, 0)).unwrap();
        let (head, body) = m.split_once("\r\n\r\n").unwrap();
        let names: Vec<&str> = head
            .split("\r\n")
            .filter(|l| !l.starts_with(' '))
            .map(|l| l.split_once(':').unwrap().0)
            .collect();
        assert_eq!(
            names,
            [
                "Date",
                "From",
                "To",
                "Subject",
                "Message-ID",
                "Auto-Submitted",
                &format!("X-{}-Event-Id", crabitty_brand::PROTOCOL_HEADER_PREFIX),
                "MIME-Version",
                "Content-Type"
            ]
        );
        // Every body line is a boundary, a part header, empty, or base64.
        for l in body.split("\r\n") {
            assert!(
                l.is_empty()
                    || l.starts_with("--=_")
                    || l.starts_with("Content-")
                    || l.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)),
                "{l:?}"
            );
            assert_ne!(l, ".");
        }
        let parts: Vec<String> = body
            .split("\r\n\r\n")
            .skip(1)
            .map(|p| {
                let b64: String = p.lines().take_while(|l| !l.starts_with("--")).collect();
                String::from_utf8(b64::decode(&b64).unwrap()).unwrap()
            })
            .collect();
        assert!(!parts[0].contains("https://") && !parts[0].contains('\u{202e}'));
        assert!(parts[1].contains("&lt;script&gt;") && !parts[1].contains("<script>"));
        assert!(!parts[1].contains("https://"));
    }

    #[test]
    fn odd_event_ids_stay_out_of_headers() {
        let m = String::from_utf8(compose(&cfg(), "x\r\nBcc: y", "c", "t", 0)).unwrap();
        assert!(!m.contains("Bcc"));
        assert!(!m.contains("Event-Id"));
    }

    #[test]
    fn stable_across_attempts() {
        let a = compose(&cfg(), "E1", "c", "t", 5);
        let b = compose(&cfg(), "E1", "c", "t", 5);
        assert_eq!(a, b);
        assert_ne!(a, compose(&cfg(), "E1", "d", "t", 5));
    }
}
