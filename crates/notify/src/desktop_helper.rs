//! The `notify-desktop` helper format (`docs/specs/remote-sessions.md`
//! 14.4, 26.2). Complete (WP-0).
//!
//! With no client connected, a daemon on a desktop shows a notification
//! through the plugin tool's `notify-desktop` subcommand, one process per
//! notification: the request on the helper's standard input, the response
//! on its standard output. WP-TOOL serves it; WP-EVENTS calls it.
//!
//! - Request: `b"HND1"`, `title: str` (at most 256 B), `body: str` (at most
//!   1024 B), `urgency: u8` (0 low, 1 normal, 2 critical).
//! - Response: `b"HNR1"`, `status: u8` (0 shown, 1 no notification
//!   service, 2 failed), `message: str` (at most 1024 B).
//! - `str` is a `u32` little-endian length and that many UTF-8 bytes;
//!   lengths are checked before allocation; trailing bytes are refused.

/// Request magic.
pub const REQUEST_MAGIC: [u8; 4] = *b"HND1";
/// Response magic.
pub const RESPONSE_MAGIC: [u8; 4] = *b"HNR1";
/// Cap of `title`.
pub const TITLE_MAX: usize = 256;
/// Cap of `body` and `message`.
pub const BODY_MAX: usize = 1024;

/// A notification to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopRequest {
    /// Title.
    pub title: String,
    /// Body.
    pub body: String,
    /// 0 low, 1 normal, 2 critical.
    pub urgency: u8,
}

/// What happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopStatus {
    /// Shown.
    Shown = 0,
    /// No notification service on the session bus (or no bus).
    NoService = 1,
    /// Anything else.
    Failed = 2,
}

/// The helper's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopResponse {
    /// Status.
    pub status: DesktopStatus,
    /// A message (may be empty).
    pub message: String,
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.0.len() < n {
            return Err("truncated".into());
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn str(&mut self, max: usize, what: &str) -> Result<String, String> {
        let l = self.take(4)?;
        let n = u32::from_le_bytes([l[0], l[1], l[2], l[3]]) as usize;
        if n > max {
            return Err(format!("{what} longer than {max} bytes"));
        }
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| format!("{what} is not UTF-8"))
    }
    fn end(&self) -> Result<(), String> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err("trailing bytes".into())
        }
    }
}

/// Encodes a request.
#[must_use]
pub fn encode_request(r: &DesktopRequest) -> Vec<u8> {
    let mut out = REQUEST_MAGIC.to_vec();
    put_str(&mut out, &r.title);
    put_str(&mut out, &r.body);
    out.push(r.urgency);
    out
}

/// Decodes and checks a request.
pub fn decode_request(b: &[u8]) -> Result<DesktopRequest, String> {
    let mut r = Reader(b);
    if r.take(4)? != REQUEST_MAGIC {
        return Err("bad magic".into());
    }
    let title = r.str(TITLE_MAX, "title")?;
    let body = r.str(BODY_MAX, "body")?;
    let urgency = r.u8()?;
    if urgency > 2 {
        return Err("unknown urgency".into());
    }
    r.end()?;
    Ok(DesktopRequest {
        title,
        body,
        urgency,
    })
}

/// Encodes a response.
#[must_use]
pub fn encode_response(r: &DesktopResponse) -> Vec<u8> {
    let mut out = RESPONSE_MAGIC.to_vec();
    out.push(r.status as u8);
    put_str(&mut out, &r.message);
    out
}

/// Decodes and checks a response.
pub fn decode_response(b: &[u8]) -> Result<DesktopResponse, String> {
    let mut r = Reader(b);
    if r.take(4)? != RESPONSE_MAGIC {
        return Err("bad magic".into());
    }
    let status = match r.u8()? {
        0 => DesktopStatus::Shown,
        1 => DesktopStatus::NoService,
        2 => DesktopStatus::Failed,
        _ => return Err("unknown status".into()),
    };
    let message = r.str(BODY_MAX, "message")?;
    r.end()?;
    Ok(DesktopResponse { status, message })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_and_round_trip() {
        let req = DesktopRequest {
            title: "T".into(),
            body: "b".into(),
            urgency: 1,
        };
        assert_eq!(
            encode_request(&req),
            [
                b'H', b'N', b'D', b'1', 1, 0, 0, 0, b'T', 1, 0, 0, 0, b'b', 1
            ]
        );
        assert_eq!(decode_request(&encode_request(&req)).unwrap(), req);
        let resp = DesktopResponse {
            status: DesktopStatus::NoService,
            message: "no bus".into(),
        };
        assert_eq!(decode_response(&encode_response(&resp)).unwrap(), resp);
    }

    #[test]
    fn hostile_input_is_refused() {
        let ok = encode_request(&DesktopRequest {
            title: "t".into(),
            body: String::new(),
            urgency: 0,
        });
        for cut in 0..ok.len() {
            assert!(decode_request(&ok[..cut]).is_err(), "cut {cut}");
        }
        let mut trailing = ok.clone();
        trailing.push(0);
        assert!(decode_request(&trailing).is_err());
        let mut urgency = ok.clone();
        *urgency.last_mut().unwrap() = 3;
        assert!(decode_request(&urgency).is_err());
        let mut long = REQUEST_MAGIC.to_vec();
        long.extend_from_slice(&(TITLE_MAX as u32 + 1).to_le_bytes());
        assert!(decode_request(&long).is_err());
        assert!(decode_response(b"HNR1\x09\0\0\0\0").is_err());
        assert!(decode_response(b"HNR1\x00\x01\0\0\0\xff").is_err());
    }
}
