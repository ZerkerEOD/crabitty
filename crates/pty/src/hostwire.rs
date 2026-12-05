//! The frames of a pane host's control pipe (Windows), and the claim on a
//! pane that one process hands another.
//!
//! A pane host is a small process that starts one pane's program on a
//! pseudoconsole and keeps the pseudoconsole alive, so that the process
//! that shows the pane (its holder: a window, the session daemon) can
//! change. Its control pipe carries these frames:
//!
//! ```text
//! holder   → host   Open { token, spawn }    host → holder    Opened(handles)
//! holder   → host   Resize(size) | Close
//! holder   → host   Arm { token, deadline }  host → holder    Armed
//! claimant → host   Claim { token }          host → claimant  Claimed(handles)
//! host     → any    Failed(text)
//! ```
//!
//! The host answers `Open`, `Arm` and `Claim` and nothing else, so a
//! holder reads the control pipe only right after one of those. The
//! `Open` token is the holder's own secret; the host keeps it and checks
//! nothing with it yet (the holder is the process that started the host,
//! which the host knows by its process id).
//!
//! Frame: `len: u32` little-endian (1 to [`MAX_FRAME`]), then one
//! [`HostMsg`] in postcard with nothing after it. Every buffer that holds
//! a frame is wiped when dropped, and so is every [`Token`]. Compiled on
//! every system so that the frames are tested everywhere; only Windows
//! sends them.

use std::fmt;

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

/// This build's version of the control pipe.
pub const VERSION: u32 = 1;
/// The largest frame.
pub const MAX_FRAME: usize = 256 << 10;
/// Bytes of one text (a program, an argument, a folder, an environment
/// name or value, a message): the longest Windows command line.
pub const MAX_TEXT: usize = 32 << 10;
/// Arguments of one program.
pub const MAX_ARGS: usize = 1024;
/// Environment changes of one program.
pub const MAX_ENV: usize = 1024;
/// Bytes of a pipe name.
pub const MAX_PIPE_NAME: usize = 256;
/// Bytes of a secret.
pub const TOKEN_LEN: usize = 16;
/// The longest an armed host waits for a claim, in milliseconds.
pub const MAX_ARM_MS: u32 = 120_000;
/// The prefix of every local named pipe.
pub const PIPE_PREFIX: &str = r"\\.\pipe\";

/// A secret of [`TOKEN_LEN`] random bytes: wiped when dropped, never
/// printed. Compare two with [`Token::same`], which takes the same time
/// whatever the bytes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token(
    /// The secret's bytes.
    pub [u8; TOKEN_LEN],
);

impl Token {
    /// Whether `self` and `other` are the same secret, in a time that does
    /// not depend on where they differ.
    #[must_use]
    pub fn same(&self, other: &Token) -> bool {
        self.0
            .iter()
            .zip(other.0.iter())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(hidden)")
    }
}

/// What one process gives another so that it can take a pane from the
/// pane's host: the host's process id and control pipe, the secret the
/// host was armed with, and the pane's program. The secret is wiped when
/// the claim is dropped and never printed.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostClaim {
    /// The pane host's process id.
    pub host_pid: u32,
    /// The host's control pipe (`\\.\pipe\…`).
    pub pipe: String,
    /// The secret the host was armed with.
    pub token: Token,
    /// The pane's program's process id.
    pub child_pid: u32,
}

impl fmt::Debug for HostClaim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostClaim")
            .field("host_pid", &self.host_pid)
            .field("pipe", &self.pipe)
            .field("token", &self.token)
            .field("child_pid", &self.child_pid)
            .finish()
    }
}

/// Which pseudoconsole the host uses (`crate::ConptySource`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConptyMsg {
    /// The bundled one beside the host if it loads, else the system's.
    Auto,
    /// Only the bundled one in this folder.
    Bundled(String),
    /// Only the system's.
    Inbox,
}

/// The program a host starts (`crate::SpawnOptions`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnMsg {
    /// Program path or name.
    pub program: String,
    /// Arguments, not including the program name.
    pub args: Vec<String>,
    /// Working folder; `None` keeps the host's.
    pub cwd: Option<String>,
    /// Start from the host's environment (`true`) or from an empty one.
    pub inherit_env: bool,
    /// Changes applied in order: `Some` sets, `None` removes.
    pub env: Vec<(String, Option<String>)>,
    /// Columns, rows, pixel width, pixel height.
    pub size: [u16; 4],
    /// Which pseudoconsole.
    pub conpty: ConptyMsg,
}

/// Handle values the host duplicated into the receiving process, and the
/// program's process id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handles {
    /// The read end of the program's output.
    pub reader: u64,
    /// The write end of the program's input.
    pub writer: u64,
    /// The program's process.
    pub process: u64,
    /// The program's job.
    pub job: u64,
    /// The program's process id.
    pub child_pid: u32,
    /// Whether the host uses the bundled pseudoconsole (else the system's).
    pub bundled: bool,
}

/// One frame of the control pipe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostMsg {
    /// Holder: start the program; `token` is the holder's own secret.
    Open {
        /// The holder's secret.
        token: Token,
        /// What to start.
        spawn: SpawnMsg,
    },
    /// Holder: a new size (columns, rows, pixel width, pixel height).
    Resize([u16; 4]),
    /// Holder: end the pane.
    Close,
    /// Holder: keep the pane when the holder goes, until `deadline_ms` have
    /// passed, for whoever claims it with `token`.
    Arm {
        /// The claimant's secret.
        token: Token,
        /// How long the host waits for a claim.
        deadline_ms: u32,
    },
    /// Claimant: take the pane.
    Claim {
        /// The secret the host was armed with.
        token: Token,
    },
    /// Host: the program runs; its handles are in the holder.
    Opened(Handles),
    /// Host: the pane is the claimant's; its handles are in the claimant.
    Claimed(Handles),
    /// Host: refused or failed (at most [`MAX_TEXT`] bytes).
    Failed(String),
    /// Host: the arm took effect; a claim with its token is accepted until
    /// its deadline.
    Armed,
}

/// Why a frame was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostWireError {
    /// The message does not fit a frame.
    TooLarge,
    /// The bytes are not one valid frame.
    Invalid(&'static str),
}

impl fmt::Display for HostWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => f.write_str("pane host frame too large"),
            Self::Invalid(w) => write!(f, "invalid pane host frame ({w})"),
        }
    }
}

impl std::error::Error for HostWireError {}

/// A frame buffer, wiped when dropped.
pub type Frame = Zeroizing<Vec<u8>>;

/// Encodes `m` as one frame (length and body).
pub fn encode(m: &HostMsg) -> Result<Frame, HostWireError> {
    let body =
        Zeroizing::new(postcard::to_allocvec(m).map_err(|_| HostWireError::Invalid("encode"))?);
    if body.is_empty() || body.len() > MAX_FRAME {
        return Err(HostWireError::TooLarge);
    }
    let len = u32::try_from(body.len()).map_err(|_| HostWireError::TooLarge)?;
    let mut f = Zeroizing::new(Vec::with_capacity(body.len() + 4));
    f.extend_from_slice(&len.to_le_bytes());
    f.extend_from_slice(&body);
    Ok(f)
}

/// Decodes and checks one frame body: postcard without trailing bytes,
/// texts and lists within their caps, a size with columns and rows.
pub fn decode(body: &[u8]) -> Result<HostMsg, HostWireError> {
    if body.is_empty() || body.len() > MAX_FRAME {
        return Err(HostWireError::Invalid("frame size"));
    }
    let (m, rest): (HostMsg, &[u8]) =
        postcard::take_from_bytes(body).map_err(|_| HostWireError::Invalid("encoding"))?;
    if !rest.is_empty() {
        return Err(HostWireError::Invalid("trailing bytes"));
    }
    validate(&m)?;
    Ok(m)
}

fn text_ok(s: &str) -> bool {
    s.len() <= MAX_TEXT
}

fn size_ok(s: [u16; 4]) -> bool {
    s[0] > 0 && s[1] > 0
}

fn validate(m: &HostMsg) -> Result<(), HostWireError> {
    let bad = HostWireError::Invalid;
    match m {
        HostMsg::Open { spawn, .. } => {
            let s = spawn;
            if s.program.is_empty() || !text_ok(&s.program) {
                return Err(bad("program"));
            }
            if s.args.len() > MAX_ARGS || s.args.iter().any(|a| !text_ok(a)) {
                return Err(bad("arguments"));
            }
            if s.cwd.as_deref().is_some_and(|c| !text_ok(c)) {
                return Err(bad("folder"));
            }
            if s.env.len() > MAX_ENV
                || s.env.iter().any(|(k, v)| {
                    k.is_empty() || !text_ok(k) || v.as_deref().is_some_and(|v| !text_ok(v))
                })
            {
                return Err(bad("environment"));
            }
            if let ConptyMsg::Bundled(dir) = &s.conpty
                && !text_ok(dir)
            {
                return Err(bad("console folder"));
            }
            if !size_ok(s.size) {
                return Err(bad("size"));
            }
        }
        HostMsg::Resize(size) => {
            if !size_ok(*size) {
                return Err(bad("size"));
            }
        }
        HostMsg::Arm { deadline_ms, .. } => {
            if *deadline_ms == 0 || *deadline_ms > MAX_ARM_MS {
                return Err(bad("deadline"));
            }
        }
        HostMsg::Opened(h) | HostMsg::Claimed(h) => {
            if h.child_pid == 0 {
                return Err(bad("process id"));
            }
        }
        HostMsg::Failed(t) => {
            if !text_ok(t) {
                return Err(bad("message"));
            }
        }
        HostMsg::Close | HostMsg::Claim { .. } | HostMsg::Armed => {}
    }
    Ok(())
}

/// Whether `name` may be a pane host's control pipe: a local pipe name
/// (`\\.\pipe\…`) of at most [`MAX_PIPE_NAME`] bytes without control
/// characters or further backslashes. A claim with any other name is
/// refused before anything is opened.
#[must_use]
pub fn pipe_name_ok(name: &str) -> bool {
    name.len() <= MAX_PIPE_NAME
        && name.strip_prefix(PIPE_PREFIX).is_some_and(|rest| {
            !rest.is_empty() && !rest.contains('\\') && !rest.chars().any(char::is_control)
        })
}

/// Whether `claim` may be used: a pipe name that passes [`pipe_name_ok`]
/// and process ids that are not 0.
#[must_use]
pub fn claim_ok(claim: &HostClaim) -> bool {
    pipe_name_ok(&claim.pipe) && claim.host_pid != 0 && claim.child_pid != 0
}

/// The control pipe of a pane host: `\\.\pipe\<dir>-pane-<sid>-<random>`,
/// where `dir` is the product's folder name, `sid` the account's security
/// identifier and `random` a random hexadecimal name part.
#[must_use]
pub fn control_pipe_name(dir: &str, sid: &str, random: &str) -> String {
    format!("{PIPE_PREFIX}{dir}-pane-{sid}-{random}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn() -> SpawnMsg {
        SpawnMsg {
            program: "pwsh.exe".into(),
            args: vec!["-NoLogo".into()],
            cwd: Some(r"C:\Users\a".into()),
            inherit_env: true,
            env: vec![
                ("TERM".into(), Some("xterm-256color".into())),
                ("X".into(), None),
            ],
            size: [80, 24, 0, 0],
            conpty: ConptyMsg::Bundled(r"C:\P".into()),
        }
    }

    fn handles() -> Handles {
        Handles {
            reader: 0x10,
            writer: 0x14,
            process: 0x18,
            job: 0x1c,
            child_pid: 4242,
            bundled: false,
        }
    }

    fn every_kind() -> Vec<HostMsg> {
        vec![
            HostMsg::Open {
                token: Token([7; TOKEN_LEN]),
                spawn: spawn(),
            },
            HostMsg::Resize([100, 30, 800, 600]),
            HostMsg::Close,
            HostMsg::Arm {
                token: Token([9; TOKEN_LEN]),
                deadline_ms: 30_000,
            },
            HostMsg::Claim {
                token: Token([9; TOKEN_LEN]),
            },
            HostMsg::Opened(handles()),
            HostMsg::Claimed(handles()),
            HostMsg::Failed("no".into()),
            HostMsg::Armed,
        ]
    }

    /// Broken, this shows a kind that does not come back as it was sent
    /// (a field lost or reordered in the encoding).
    #[test]
    fn every_kind_round_trips() {
        for m in every_kind() {
            let f = encode(&m).unwrap();
            assert_eq!(
                u32::from_le_bytes(f[..4].try_into().unwrap()) as usize,
                f.len() - 4
            );
            assert_eq!(decode(&f[4..]).unwrap(), m);
        }
    }

    /// Broken, this shows the bytes of a frame a claimant sends having
    /// changed: a holder of a newer build (the daemon after a live upgrade)
    /// could then no longer claim a pane from a host of an older build,
    /// which keeps running at its own version until its pane ends.
    #[test]
    fn the_frames_a_newer_build_sends_an_older_host_keep_their_bytes() {
        let f = encode(&HostMsg::Close).unwrap();
        assert_eq!(&f[..], &[1, 0, 0, 0, 2]);
        let f = encode(&HostMsg::Claim {
            token: Token([9; TOKEN_LEN]),
        })
        .unwrap();
        let mut want = vec![17, 0, 0, 0, 4];
        want.extend_from_slice(&[9; TOKEN_LEN]);
        assert_eq!(&f[..], &want[..]);
        let f = encode(&HostMsg::Arm {
            token: Token([9; TOKEN_LEN]),
            deadline_ms: 30_000,
        })
        .unwrap();
        let mut want = vec![20, 0, 0, 0, 3];
        want.extend_from_slice(&[9; TOKEN_LEN]);
        want.extend_from_slice(&[0xb0, 0xea, 0x01]);
        assert_eq!(&f[..], &want[..]);
        let f = encode(&HostMsg::Resize([100, 30, 0, 0])).unwrap();
        assert_eq!(&f[..], &[5, 0, 0, 0, 1, 100, 30, 0, 0]);
        let f = encode(&HostMsg::Armed).unwrap();
        assert_eq!(&f[..], &[1, 0, 0, 0, 8]);
    }

    /// Broken, this shows a frame with extra or missing bytes, an empty
    /// program, a size without columns, an endless arm or an oversized
    /// text being accepted.
    #[test]
    fn hostile_frames_are_refused() {
        let f = encode(&HostMsg::Close).unwrap();
        let mut b = f[4..].to_vec();
        b.push(0);
        assert!(decode(&b).is_err());
        assert!(decode(&[]).is_err());
        let f = encode(&every_kind()[0]).unwrap();
        for n in 0..f.len() - 4 {
            assert!(decode(&f[4..4 + n]).is_err(), "prefix {n}");
        }
        let mut s = spawn();
        s.program.clear();
        let f = encode(&HostMsg::Open {
            token: Token([1; TOKEN_LEN]),
            spawn: s,
        })
        .unwrap();
        assert!(decode(&f[4..]).is_err());
        let f = encode(&HostMsg::Resize([0, 24, 0, 0])).unwrap();
        assert!(decode(&f[4..]).is_err());
        for deadline_ms in [0, MAX_ARM_MS + 1] {
            let f = encode(&HostMsg::Arm {
                token: Token([1; TOKEN_LEN]),
                deadline_ms,
            })
            .unwrap();
            assert!(decode(&f[4..]).is_err(), "{deadline_ms}");
        }
        let f = encode(&HostMsg::Failed("x".repeat(MAX_TEXT + 1))).unwrap();
        assert!(decode(&f[4..]).is_err());
    }

    /// Broken, this shows the secret of a claim in a log line or an error
    /// message.
    #[test]
    fn a_claim_never_prints_its_secret() {
        let claim = HostClaim {
            host_pid: 1,
            pipe: control_pipe_name("x", "S-1-5-21-1-2-3-1001", "00ff"),
            token: Token([0xab; TOKEN_LEN]),
            child_pid: 2,
        };
        let shown = format!("{claim:?}");
        assert!(!shown.contains("171"), "{shown}");
        assert!(!shown.to_ascii_lowercase().contains("ab, ab"), "{shown}");
        assert!(shown.contains("hidden"), "{shown}");
    }

    /// Broken, this shows two different secrets taken for the same one,
    /// or the same one refused.
    #[test]
    fn tokens_compare_by_every_byte() {
        let a = Token([1; TOKEN_LEN]);
        let mut other = [1; TOKEN_LEN];
        other[TOKEN_LEN - 1] = 2;
        assert!(a.same(&Token([1; TOKEN_LEN])));
        assert!(!a.same(&Token(other)));
    }

    /// Broken, this shows a claim naming a pipe on another computer, a
    /// file, or a name with control characters being used.
    #[test]
    fn only_local_pipe_names_pass() {
        let ok = control_pipe_name("x", "S-1-5-21-1-2-3-1001", "00ff");
        assert!(pipe_name_ok(&ok));
        for bad in [
            r"\\server\pipe\x",
            r"C:\x",
            r"\\.\pipe\",
            r"\\.\pipe\a\b",
            "\\\\.\\pipe\\a\u{7}",
        ] {
            assert!(!pipe_name_ok(bad), "{bad}");
        }
        assert!(!pipe_name_ok(&format!(
            "{PIPE_PREFIX}{}",
            "a".repeat(MAX_PIPE_NAME)
        )));
        let mut claim = HostClaim {
            host_pid: 1,
            pipe: ok,
            token: Token([1; TOKEN_LEN]),
            child_pid: 2,
        };
        assert!(claim_ok(&claim));
        claim.host_pid = 0;
        assert!(!claim_ok(&claim));
    }
}
