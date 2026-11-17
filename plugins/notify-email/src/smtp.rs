//! The SMTP submission client:
//!
//! - RFC 5321 (SMTP): replies (`NNN-text` continuation lines, `NNN text`
//!   last), `EHLO`, `MAIL FROM:<..>`, `RCPT TO:<..>`, `DATA` with
//!   dot-stuffing (section 4.5.2) and the final `.`, `QUIT`.
//! - RFC 3207 (STARTTLS): required in `starttls` mode; the client refuses
//!   to go on in plain text when the server does not offer it, discards
//!   nothing the server sent before the handshake (anything buffered after
//!   the `220` is an injection attempt, section 5: the delivery fails),
//!   and repeats `EHLO` over TLS.
//! - RFC 8314 (implicit TLS): TLS from the first byte.
//! - RFC 4954 (AUTH) with the PLAIN mechanism (RFC 4616) as an initial
//!   response, only over TLS; the line is wiped after sending.
//!
//! Classification: a `4xx` reply and network errors are retried, a `5xx`
//! reply and a missing capability are not. Server text is untrusted: one
//! line, printable, at most 200 characters in any message.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use crate::b64;
use crate::options::{Config, TlsMode};

/// A byte stream (plain TCP or TLS over it).
pub trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

/// Starts TLS on a connected socket.
pub trait TlsConnect {
    /// Runs the handshake for `server_name` (certificate checked against
    /// it) and returns the encrypted stream.
    fn connect(&self, server_name: &str, tcp: TcpStream) -> Result<Box<dyn Stream>, Failure>;
}

/// Why a submission failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// Worth retrying later.
    pub retryable: bool,
    /// For the event log (never the password).
    pub message: String,
}

impl Failure {
    /// Retried.
    pub fn retry(m: impl Into<String>) -> Self {
        Self {
            retryable: true,
            message: m.into(),
        }
    }
    /// Not retried.
    pub fn fatal(m: impl Into<String>) -> Self {
        Self {
            retryable: false,
            message: m.into(),
        }
    }
}

/// The whole submission must end within this (inside the host's 10 s
/// budget for a `deliver` call).
pub const DEADLINE: Duration = Duration::from_millis(9_000);

/// Longest reply line accepted (RFC 5321 4.5.3.1.5 says 512 with the code).
const MAX_LINE: usize = 1000;
/// Most lines of one reply.
const MAX_LINES: usize = 64;

/// One reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    /// The three-digit code.
    pub code: u16,
    /// The text of each line (after the code and separator).
    pub lines: Vec<String>,
}

impl Reply {
    fn text(&self) -> String {
        let t = self.lines.join(" ");
        let t: String = t.chars().filter(|c| !c.is_control()).take(200).collect();
        t.trim().to_owned()
    }

    fn failure(&self, what: &str) -> Failure {
        let message = format!("{what}: the server answered {} {}", self.code, self.text());
        if (400..500).contains(&self.code) {
            Failure::retry(message)
        } else {
            Failure::fatal(message)
        }
    }
}

struct Wire<S> {
    s: S,
    buf: Vec<u8>,
    start: Instant,
}

fn io_failure(e: &std::io::Error) -> Failure {
    let what = match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => "timed out",
        std::io::ErrorKind::UnexpectedEof => "the server closed the connection",
        _ => "the connection failed",
    };
    Failure::retry(format!("{what} ({})", e.kind()))
}

impl<S: Read + Write> Wire<S> {
    fn check_deadline(&self) -> Result<(), Failure> {
        if self.start.elapsed() > DEADLINE {
            return Err(Failure::retry("the server took too long"));
        }
        Ok(())
    }

    fn line(&mut self) -> Result<String, Failure> {
        loop {
            if let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let raw: Vec<u8> = self.buf.drain(..=i).collect();
                let raw = raw.strip_suffix(b"\n").unwrap_or(&raw);
                let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
                return Ok(String::from_utf8_lossy(raw).into_owned());
            }
            if self.buf.len() > MAX_LINE {
                return Err(Failure::fatal("the server sent an overlong line"));
            }
            self.check_deadline()?;
            let mut chunk = [0u8; 1024];
            let n = self.s.read(&mut chunk).map_err(|e| io_failure(&e))?;
            if n == 0 {
                return Err(Failure::retry("the server closed the connection"));
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    fn reply(&mut self) -> Result<Reply, Failure> {
        let mut lines = Vec::new();
        let mut code = None;
        loop {
            let l = self.line()?;
            let b = l.as_bytes();
            let ok = b.len() >= 3
                && b[..3].iter().all(u8::is_ascii_digit)
                && (b.len() == 3 || b[3] == b' ' || b[3] == b'-');
            if !ok {
                return Err(Failure::fatal("the server sent a malformed reply"));
            }
            let c: u16 = l[..3].parse().unwrap_or(0);
            if *code.get_or_insert(c) != c || !(200..600).contains(&c) {
                return Err(Failure::fatal("the server sent a malformed reply"));
            }
            lines.push(l.get(4..).unwrap_or("").to_owned());
            if b.len() == 3 || b[3] == b' ' {
                return Ok(Reply { code: c, lines });
            }
            if lines.len() >= MAX_LINES {
                return Err(Failure::fatal("the server sent an overlong reply"));
            }
        }
    }

    fn send(&mut self, data: &[u8]) -> Result<(), Failure> {
        self.check_deadline()?;
        self.s.write_all(data).map_err(|e| io_failure(&e))?;
        self.s.flush().map_err(|e| io_failure(&e))
    }

    fn command(&mut self, line: &str) -> Result<Reply, Failure> {
        debug_assert!(!line.contains(['\r', '\n']));
        self.send(format!("{line}\r\n").as_bytes())?;
        self.reply()
    }

    /// `EHLO`; the extension keywords (upper case) with their parameters.
    fn ehlo(&mut self, name: &str) -> Result<Vec<String>, Failure> {
        let r = self.command(&format!("EHLO {name}"))?;
        if r.code != 250 {
            return Err(r.failure("EHLO"));
        }
        Ok(r.lines
            .iter()
            .skip(1)
            .map(|l| l.to_ascii_uppercase())
            .collect())
    }
}

fn has(ext: &[String], keyword: &str) -> bool {
    ext.iter().any(|e| e.split(' ').next() == Some(keyword))
}

fn auth_plain_offered(ext: &[String]) -> bool {
    ext.iter().any(|e| {
        let mut w = e.split(' ');
        w.next() == Some("AUTH") && w.any(|m| m == "PLAIN")
    })
}

/// The DATA payload: CRLF line ends, lines starting with `.` doubled
/// (RFC 5321 4.5.2), the terminating `.` line appended.
pub fn dot_stuff(message: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(message.len() + 16);
    let text = String::from_utf8_lossy(message);
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with('.') {
            out.push(b'.');
        }
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    // `split` yields an empty last piece after a final line end.
    if message.ends_with(b"\n") {
        out.truncate(out.len() - 2);
    }
    out.extend_from_slice(b".\r\n");
    out
}

/// Submits `message` on a connected socket (the broker's). `password` is
/// the channel's secret, needed when the options name a user.
pub fn submit(
    tcp: TcpStream,
    c: &Config,
    password: Option<&str>,
    message: &[u8],
    tls: &dyn TlsConnect,
) -> Result<String, Failure> {
    let start = Instant::now();
    let _ = tcp.set_read_timeout(Some(DEADLINE));
    let _ = tcp.set_write_timeout(Some(DEADLINE));
    if c.username.is_some() && password.is_none_or(str::is_empty) {
        return Err(Failure::fatal(
            "the channel names a user but has no secret (the password): notify secret set",
        ));
    }
    let mut w: Wire<Box<dyn Stream>> = match c.tls {
        TlsMode::Implicit => Wire {
            s: tls.connect(&c.host, tcp)?,
            buf: Vec::new(),
            start,
        },
        TlsMode::StartTls => {
            let mut plain = Wire {
                s: tcp,
                buf: Vec::new(),
                start,
            };
            let greeting = plain.reply()?;
            if greeting.code != 220 {
                return Err(greeting.failure("greeting"));
            }
            let ext = plain.ehlo(&c.helo)?;
            if !has(&ext, "STARTTLS") {
                return Err(Failure::fatal(
                    "the server does not offer STARTTLS; nothing was sent in plain text",
                ));
            }
            let r = plain.command("STARTTLS")?;
            if r.code != 220 {
                return Err(r.failure("STARTTLS"));
            }
            if !plain.buf.is_empty() {
                return Err(Failure::fatal(
                    "the server sent data before the TLS handshake (refused, RFC 3207 section 5)",
                ));
            }
            Wire {
                s: tls.connect(&c.host, plain.s)?,
                buf: Vec::new(),
                start,
            }
        }
    };
    if c.tls == TlsMode::Implicit {
        let greeting = w.reply()?;
        if greeting.code != 220 {
            return Err(greeting.failure("greeting"));
        }
    }
    let ext = w.ehlo(&c.helo)?;
    if let Some(user) = &c.username {
        if !auth_plain_offered(&ext) {
            return Err(Failure::fatal(
                "the server does not offer AUTH PLAIN over TLS",
            ));
        }
        let mut cred = Zeroizing::new(Vec::with_capacity(user.len() + 64));
        cred.push(0);
        cred.extend_from_slice(user.as_bytes());
        cred.push(0);
        cred.extend_from_slice(password.unwrap_or("").as_bytes());
        let mut line = Zeroizing::new(String::from("AUTH PLAIN "));
        line.push_str(&b64::encode(&cred));
        line.push_str("\r\n");
        w.send(line.as_bytes())?;
        let r = w.reply()?;
        if r.code != 235 {
            return Err(r.failure("authentication"));
        }
    }
    let r = w.command(&format!("MAIL FROM:<{}>", c.from))?;
    if r.code != 250 {
        return Err(r.failure("MAIL FROM"));
    }
    for to in &c.to {
        let r = w.command(&format!("RCPT TO:<{to}>"))?;
        if r.code != 250 && r.code != 251 {
            return Err(r.failure("RCPT TO"));
        }
    }
    let r = w.command("DATA")?;
    if r.code != 354 {
        return Err(r.failure("DATA"));
    }
    w.send(&dot_stuff(message))?;
    let r = w.reply()?;
    if r.code != 250 {
        return Err(r.failure("the message"));
    }
    let receipt = r.text();
    // The message is accepted; the goodbye is best effort.
    let _ = w.command("QUIT");
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_stuffing() {
        assert_eq!(
            dot_stuff(b"a\r\n.b\r\n..c\r\n"),
            b"a\r\n..b\r\n...c\r\n.\r\n"
        );
        assert_eq!(dot_stuff(b".\n"), b"..\r\n.\r\n");
        assert_eq!(dot_stuff(b"x"), b"x\r\n.\r\n");
    }

    #[test]
    fn replies() {
        let mut w = Wire {
            s: std::io::Cursor::new(
                b"250-a.example\r\n250-STARTTLS\r\n250 AUTH LOGIN PLAIN\r\n".to_vec(),
            ),
            buf: Vec::new(),
            start: Instant::now(),
        };
        let r = w.reply().unwrap();
        assert_eq!(r.code, 250);
        assert_eq!(r.lines, ["a.example", "STARTTLS", "AUTH LOGIN PLAIN"]);
        let ext: Vec<String> = r.lines[1..]
            .iter()
            .map(|l| l.to_ascii_uppercase())
            .collect();
        assert!(has(&ext, "STARTTLS") && auth_plain_offered(&ext));
        for bad in [
            &b"25 x\r\n"[..],
            b"250-a\r\n251 b\r\n",
            b"abc\r\n",
            b"700 x\r\n",
        ] {
            let mut w = Wire {
                s: std::io::Cursor::new(bad.to_vec()),
                buf: Vec::new(),
                start: Instant::now(),
            };
            assert!(w.reply().is_err(), "{bad:?}");
        }
        let f = Reply {
            code: 451,
            lines: vec!["4.3.0 try \u{1b}[31mlater".into()],
        }
        .failure("RCPT TO");
        assert!(f.retryable && !f.message.contains('\u{1b}'));
        assert!(
            !Reply {
                code: 550,
                lines: vec![]
            }
            .failure("x")
            .retryable
        );
    }
}
