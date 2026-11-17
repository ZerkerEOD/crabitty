//! `net.fetch` through the plugin tool (ADR 0127 amendment "Plugin network
//! fetches out of the GUI process"): the GUI links no TLS stack; the
//! broker ([`crate::net`]) checks the URL, the patterns, the addresses and
//! every redirect as before, and hands each single exchange to
//! `<plugin tool> net-fetch`, a short-lived child that performs it with
//! the registry's HTTPS transport (platform TLS and roots), connecting only
//! to the addresses the broker pinned.
//!
//! The exchange on the child's standard input and output is this module's
//! small binary format (both sides are this crate, so it is not a public
//! protocol): a magic, then fields in order; integers little-endian;
//! strings and byte strings as a `u32` length and the bytes. Every length is
//! checked against what is left and against the limits below before
//! anything is allocated.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::net::{NetError, NetRequest, NetResponse, NetTransport, Url};

/// Request magic.
pub const REQUEST_MAGIC: &[u8; 4] = b"HNF1";
/// Response magic.
pub const RESPONSE_MAGIC: &[u8; 4] = b"HNR1";
/// Largest URL, header name or value, address or message.
const MAX_STRING: usize = 64 << 10;
/// Most headers or addresses.
const MAX_ITEMS: usize = 256;
/// Largest body either way.
pub const MAX_BODY: usize = crate::net::MAX_BODY;
/// Time the child gets beyond the request's own deadline (start-up, exit).
const CHILD_SLACK: Duration = Duration::from_secs(5);

/// One exchange as the child receives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperRequest {
    /// Method.
    pub method: String,
    /// Absolute URL.
    pub url: String,
    /// Connect only to these.
    pub addrs: Vec<SocketAddr>,
    /// Headers.
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Vec<u8>,
    /// Deadline of the exchange.
    pub timeout_ms: u64,
    /// Response body cap.
    pub max_body: u64,
    /// Plain `http` may also go to the private and link-local addresses
    /// in `addrs` (the relay's `allow_http_private`, remote-sessions spec
    /// 15.4; off by default). Without it plain `http` reaches loopback
    /// only; never public addresses either way. Plugins' `net.fetch` never
    /// sets it.
    pub plain_http_private: bool,
}

/// How the exchange failed in the child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperErrorKind {
    /// Refused by the transport's rules (scheme, address, header).
    Refused = 1,
    /// Over a limit.
    TooLarge = 2,
    /// Anything else (connect, TLS, timeout, protocol).
    Failed = 3,
}

/// The child's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperResponse {
    /// A response (redirects included: the broker follows them).
    Ok {
        /// Status.
        status: u16,
        /// Headers.
        headers: Vec<(String, String)>,
        /// Body.
        body: Vec<u8>,
    },
    /// Failed.
    Err(HelperErrorKind, String),
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if n > self.rest.len() {
            return Err("truncated".into());
        }
        let (a, b) = self.rest.split_at(n);
        self.rest = b;
        Ok(a)
    }
    fn u16(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, String> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64, String> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_le_bytes(a))
    }
    fn bytes(&mut self, max: usize) -> Result<&'a [u8], String> {
        let n = self.u32()? as usize;
        if n > max {
            return Err("field too long".into());
        }
        self.take(n)
    }
    fn string(&mut self) -> Result<String, String> {
        let b = self.bytes(MAX_STRING)?;
        String::from_utf8(b.to_vec()).map_err(|_| "not UTF-8".to_owned())
    }
    fn count(&mut self) -> Result<usize, String> {
        let n = self.u32()? as usize;
        if n > MAX_ITEMS {
            return Err("too many items".into());
        }
        Ok(n)
    }
    fn end(&self) -> Result<(), String> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err("trailing bytes".into())
        }
    }
}

impl HelperRequest {
    /// The bytes the child reads.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.body.len());
        out.extend_from_slice(REQUEST_MAGIC);
        put_bytes(&mut out, self.method.as_bytes());
        put_bytes(&mut out, self.url.as_bytes());
        out.extend_from_slice(&(self.addrs.len() as u32).to_le_bytes());
        for a in &self.addrs {
            put_bytes(&mut out, a.to_string().as_bytes());
        }
        out.extend_from_slice(&(self.headers.len() as u32).to_le_bytes());
        for (k, v) in &self.headers {
            put_bytes(&mut out, k.as_bytes());
            put_bytes(&mut out, v.as_bytes());
        }
        out.extend_from_slice(&self.timeout_ms.to_le_bytes());
        out.extend_from_slice(&self.max_body.to_le_bytes());
        put_bytes(&mut out, &self.body);
        out.push(u8::from(self.plain_http_private));
        out
    }

    /// Parses what the host sent (hostile-input rules: every length
    /// checked).
    pub fn decode(b: &[u8]) -> Result<Self, String> {
        let mut r = Reader { rest: b };
        if r.take(4)? != REQUEST_MAGIC {
            return Err("bad magic".into());
        }
        let method = r.string()?;
        let url = r.string()?;
        let n = r.count()?;
        let mut addrs = Vec::with_capacity(n);
        for _ in 0..n {
            addrs.push(r.string()?.parse().map_err(|_| "bad address".to_owned())?);
        }
        let n = r.count()?;
        let mut headers = Vec::with_capacity(n);
        for _ in 0..n {
            headers.push((r.string()?, r.string()?));
        }
        let timeout_ms = r.u64()?;
        let max_body = r.u64()?;
        let body = r.bytes(MAX_BODY)?.to_vec();
        let plain_http_private = match r.take(1)?[0] {
            0 => false,
            1 => true,
            _ => return Err("bad flags".into()),
        };
        r.end()?;
        Ok(Self {
            method,
            url,
            addrs,
            headers,
            body,
            timeout_ms,
            max_body,
            plain_http_private,
        })
    }
}

impl HelperResponse {
    /// The bytes the child writes.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(RESPONSE_MAGIC);
        match self {
            Self::Ok {
                status,
                headers,
                body,
            } => {
                out.push(0);
                out.extend_from_slice(&status.to_le_bytes());
                out.extend_from_slice(&(headers.len().min(MAX_ITEMS) as u32).to_le_bytes());
                for (k, v) in headers.iter().take(MAX_ITEMS) {
                    put_bytes(&mut out, k.as_bytes());
                    put_bytes(&mut out, v.as_bytes());
                }
                put_bytes(&mut out, body);
            }
            Self::Err(kind, message) => {
                out.push(*kind as u8);
                let m: String = message.chars().take(1024).collect();
                put_bytes(&mut out, m.as_bytes());
            }
        }
        out
    }

    /// Parses the child's answer.
    pub fn decode(b: &[u8]) -> Result<Self, String> {
        let mut r = Reader { rest: b };
        if r.take(4)? != RESPONSE_MAGIC {
            return Err("bad magic".into());
        }
        let tag = r.take(1)?[0];
        let out = match tag {
            0 => {
                let status = r.u16()?;
                let n = r.count()?;
                let mut headers = Vec::with_capacity(n);
                for _ in 0..n {
                    headers.push((r.string()?, r.string()?));
                }
                let body = r.bytes(MAX_BODY)?.to_vec();
                Self::Ok {
                    status,
                    headers,
                    body,
                }
            }
            1..=3 => {
                let kind = match tag {
                    1 => HelperErrorKind::Refused,
                    2 => HelperErrorKind::TooLarge,
                    _ => HelperErrorKind::Failed,
                };
                Self::Err(kind, r.string()?)
            }
            _ => return Err("bad tag".into()),
        };
        r.end()?;
        Ok(out)
    }
}

/// [`NetTransport`] over `<tool> net-fetch`.
#[derive(Clone, Debug)]
pub struct ToolNetTransport {
    /// The plugin tool.
    pub tool: PathBuf,
}

impl ToolNetTransport {
    /// The tool next to the running executable.
    pub fn beside_current_exe() -> Option<Self> {
        crate::seams::ToolCompiler::beside_current_exe().map(|c| Self { tool: c.tool })
    }
}

fn request_of(r: &NetRequest, max_body: usize) -> HelperRequest {
    HelperRequest {
        method: r.method.clone(),
        url: r.url.to_url_string(),
        addrs: r.addrs.clone(),
        headers: r.headers.clone(),
        body: r.body.clone(),
        timeout_ms: r.timeout.as_millis().min(u128::from(u64::MAX)) as u64,
        max_body: max_body as u64,
        plain_http_private: false,
    }
}

impl NetTransport for ToolNetTransport {
    fn send(&self, request: &NetRequest, max_body: usize) -> Result<NetResponse, NetError> {
        let input = request_of(request, max_body).encode();
        let mut child = Command::new(&self.tool)
            .arg("net-fetch")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| NetError::Failed(format!("cannot run the network helper: {e}")))?;
        let mut stdin = child.stdin.take();
        let writer = std::thread::spawn(move || {
            if let Some(s) = stdin.as_mut() {
                let _ = s.write_all(&input);
            }
        });
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| NetError::Failed("network helper: no output".into()))?;
        // Read on a thread so the deadline below holds even when the child
        // never writes.
        let cap = (max_body + (1 << 20)) as u64;
        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = (&mut stdout).take(cap).read_to_end(&mut buf);
            buf
        });
        let end = Instant::now() + request.timeout + CHILD_SLACK;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(2)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(NetError::Failed("timed out".into()));
                }
            }
        }
        let _ = writer.join();
        let bytes = reader
            .join()
            .map_err(|_| NetError::Failed("network helper: no output".into()))?;
        match HelperResponse::decode(&bytes)
            .map_err(|e| NetError::Failed(format!("network helper: {e}")))?
        {
            HelperResponse::Ok {
                status,
                headers,
                body,
            } => {
                if body.len() > max_body {
                    return Err(NetError::Invalid("response too large".into()));
                }
                Ok(NetResponse {
                    status,
                    headers,
                    body,
                })
            }
            HelperResponse::Err(HelperErrorKind::TooLarge, m) => Err(NetError::Invalid(m)),
            HelperResponse::Err(HelperErrorKind::Refused, m) => Err(NetError::Denied(m)),
            HelperResponse::Err(HelperErrorKind::Failed, m) => Err(NetError::Failed(m)),
        }
    }
}

/// Parses a URL the way the broker does (for the child's own check).
pub fn parse_url(s: &str) -> Result<Url, String> {
    Url::parse(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_responses_round_trip() {
        let r = HelperRequest {
            method: "POST".into(),
            url: "https://example.org/a?b".into(),
            addrs: vec![
                "93.184.216.34:443".parse().unwrap(),
                "[2001:db8::1]:443".parse().unwrap(),
            ],
            headers: vec![("accept".into(), "text/plain".into())],
            body: b"x".to_vec(),
            timeout_ms: 1500,
            max_body: 1024,
            plain_http_private: false,
        };
        assert_eq!(HelperRequest::decode(&r.encode()).unwrap(), r);
        let p = HelperRequest {
            plain_http_private: true,
            ..r.clone()
        };
        assert_eq!(HelperRequest::decode(&p.encode()).unwrap(), p);
        let mut bad = p.encode();
        *bad.last_mut().unwrap() = 2;
        assert!(HelperRequest::decode(&bad).is_err(), "unknown flag bits");
        for resp in [
            HelperResponse::Ok {
                status: 302,
                headers: vec![("location".into(), "/b".into())],
                body: vec![1, 2, 3],
            },
            HelperResponse::Err(HelperErrorKind::Refused, "no".into()),
        ] {
            assert_eq!(HelperResponse::decode(&resp.encode()).unwrap(), resp);
        }
    }

    #[test]
    fn hostile_bytes_never_panic_and_are_refused() {
        let good = HelperRequest {
            method: "GET".into(),
            url: "https://e.org/".into(),
            addrs: vec![],
            headers: vec![],
            body: vec![],
            timeout_ms: 1,
            max_body: 1,
            plain_http_private: false,
        }
        .encode();
        for cut in 0..good.len() {
            assert!(HelperRequest::decode(&good[..cut]).is_err());
        }
        let mut long = good.clone();
        long.push(0);
        assert!(HelperRequest::decode(&long).is_err(), "trailing bytes");
        let mut huge = REQUEST_MAGIC.to_vec();
        huge.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(HelperRequest::decode(&huge).is_err());
        let mut seed = 1u32;
        for _ in 0..2000 {
            let mut b = good.clone();
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let i = (seed as usize) % b.len();
            b[i] ^= (seed >> 16) as u8 | 1;
            let _ = HelperRequest::decode(&b);
            let _ = HelperResponse::decode(&b);
        }
    }
}
