//! The askpass path of brokered programs (ADR 0105, spec 8.3): `ssh`,
//! `ssh-keygen` and `ssh-add` that the broker runs for a service plugin get
//! `SSH_ASKPASS=<plugin tool>` and `SSH_ASKPASS_REQUIRE=force`. When one of
//! them needs a passphrase, a confirmation or a host-key answer it runs the
//! tool, which (in its askpass mode, [`ENV_SOCKET`] set) connects to the
//! one-time endpoint the broker opened for that program run, hands over
//! the prompt, and prints the answer on its standard output for the
//! program. The GUI shows a host-drawn prompt attributed to the plugin
//! ([`AskpassUi`]); the answer goes from the GUI to the program and never
//! passes through the plugin, which only sees the program's output.
//!
//! The endpoint (Unix): a socket in a fresh directory of mode 0700 under
//! the runtime directory, created for one `process.run` and removed when
//! the program ends. A connection is served only if its peer runs as this
//! user (`SO_PEERCRED`) and presents the 32-byte token the broker put in
//! the program's environment ([`ENV_TOKEN`]); the plugin itself cannot
//! open sockets at all (its seccomp filter refuses `socket`). On Windows
//! no endpoint is opened yet: brokered programs get no askpass helper and
//! fail to prompt (owner checklist).
//!
//! Wire (both directions on the stream, little-endian):
//!
//! | Request | |
//! |---|---|
//! | 32 bytes | token |
//! | `u8` | kind: 0 text or secret, 1 confirm (`SSH_ASKPASS_PROMPT=confirm`), 2 notice (`none`) |
//! | `u32` + bytes | prompt text, UTF-8, at most [`MAX_PROMPT`] |
//!
//! | Response | |
//! |---|---|
//! | `u8` | 0 answered, 1 cancelled |
//! | `u32` + bytes | answer, UTF-8, at most [`MAX_ANSWER`] |

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Environment variable naming the endpoint (with the brand's prefix).
pub const ENV_SOCKET: &str = "_ASKPASS_SOCKET";
/// Environment variable carrying the token, hex.
pub const ENV_TOKEN: &str = "_ASKPASS_TOKEN";
/// Longest prompt text.
pub const MAX_PROMPT: usize = 4096;
/// Longest answer.
pub const MAX_ANSWER: usize = 8192;
/// Most prompts served per program run.
pub const MAX_PROMPTS: usize = 8;

/// The full variable names: `<ENV_PREFIX>_ASKPASS_SOCKET`, `..._TOKEN`.
pub fn env_names() -> (String, String) {
    (
        format!("{}{ENV_SOCKET}", hermitty_brand::ENV_PREFIX),
        format!("{}{ENV_TOKEN}", hermitty_brand::ENV_PREFIX),
    )
}

/// What a program asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskKind {
    /// A passphrase, password, PIN or other text.
    Text,
    /// `SSH_ASKPASS_PROMPT=confirm`: yes or no.
    Confirm,
    /// `SSH_ASKPASS_PROMPT=none`: a notice (touch your key).
    Notice,
}

impl AskKind {
    /// From the byte on the wire.
    pub fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            0 => Self::Text,
            1 => Self::Confirm,
            2 => Self::Notice,
            _ => return None,
        })
    }

    /// The byte on the wire.
    pub fn byte(self) -> u8 {
        match self {
            Self::Text => 0,
            Self::Confirm => 1,
            Self::Notice => 2,
        }
    }

    /// From `SSH_ASKPASS_PROMPT`.
    pub fn from_env(v: Option<&str>) -> Self {
        match v {
            Some("confirm") => Self::Confirm,
            Some("none") => Self::Notice,
            _ => Self::Text,
        }
    }
}

/// One prompt from a brokered program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskRequest {
    /// The program the broker ran (`ssh`, `ssh-keygen`, `ssh-add`).
    pub program: String,
    /// What it asks (untrusted: a server can influence it).
    pub text: String,
    /// Which kind of prompt.
    pub kind: AskKind,
}

impl AskRequest {
    /// The host-key question (`(yes/no/[fingerprint])?`), which gets a
    /// confirmation that never auto-accepts (ADR 0105 order, item 3).
    pub fn is_host_key(&self) -> bool {
        self.text.contains("(yes/no/[fingerprint])?") || self.text.contains("(yes/no)?")
    }
}

/// Shows a prompt to the user on the plugin's behalf and waits for the
/// answer (`None` = cancelled).
pub trait AskpassUi: Send + Sync {
    /// Asks; blocks the endpoint's thread until the user answers.
    fn ask(&self, request: &AskRequest) -> Option<String>;
}

/// Writes a length-prefixed string.
pub fn write_str(w: &mut impl Write, s: &str) -> std::io::Result<()> {
    let n = u32::try_from(s.len()).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    w.write_all(&n.to_le_bytes())?;
    w.write_all(s.as_bytes())
}

/// Reads a length-prefixed string of at most `max` bytes.
pub fn read_str(r: &mut impl Read, max: usize) -> std::io::Result<String> {
    let mut n = [0u8; 4];
    r.read_exact(&mut n)?;
    let n = u32::from_le_bytes(n) as usize;
    if n > max {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut b = vec![0u8; n];
    r.read_exact(&mut b)?;
    String::from_utf8(b).map_err(|_| std::io::ErrorKind::InvalidData.into())
}

/// The helper's side: connects to `socket`, asks, returns the answer
/// (`None` = cancelled). Runs in the plugin tool's askpass mode.
#[cfg(unix)]
pub fn ask_over(
    socket: &Path,
    token: &[u8; 32],
    kind: AskKind,
    prompt: &str,
) -> std::io::Result<Option<String>> {
    let mut s = std::os::unix::net::UnixStream::connect(socket)?;
    let prompt: String = prompt.chars().take(MAX_PROMPT / 4).collect();
    let mut req = Vec::with_capacity(64 + prompt.len());
    req.extend_from_slice(token);
    req.push(kind.byte());
    write_str(&mut req, &prompt)?;
    s.write_all(&req)?;
    let mut status = [0u8; 1];
    s.read_exact(&mut status)?;
    let answer = read_str(&mut s, MAX_ANSWER)?;
    Ok((status[0] == 0).then_some(answer))
}

/// Hex of a token.
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A token from hex.
pub fn unhex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

#[cfg(unix)]
fn same(a: &[u8], b: &[u8]) -> bool {
    // Constant time over the token's length.
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The endpoint of one program run. Dropping it closes the endpoint and
/// removes its directory.
#[derive(Debug)]
pub struct AskpassServer {
    dir: PathBuf,
    socket: PathBuf,
    token: [u8; 32],
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AskpassServer {
    /// Opens an endpoint under `runtime_dir` for `program`.
    #[cfg(unix)]
    pub fn start(
        runtime_dir: &Path,
        program: &str,
        ui: Arc<dyn AskpassUi>,
    ) -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(runtime_dir)?;
        let mut token = [0u8; 32];
        getrandom::getrandom(&mut token).map_err(|e| std::io::Error::other(e.to_string()))?;
        let dir = runtime_dir.join(format!("askpass-{}", &hex(&token)[..16]));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let socket = dir.join("s");
        let listener = match std::os::unix::net::UnixListener::bind(&socket) {
            Ok(l) => l,
            Err(e) => {
                let _ = std::fs::remove_dir(&dir);
                return Err(e);
            }
        };
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let program = program.to_owned();
        let thread = std::thread::Builder::new()
            .name("askpass".into())
            .spawn(move || serve(&listener, &token, &program, ui.as_ref(), &stop2))?;
        Ok(Self {
            dir,
            socket,
            token,
            stop,
            thread: Some(thread),
        })
    }

    /// Not available on this platform.
    #[cfg(not(unix))]
    pub fn start(_: &Path, _: &str, _: Arc<dyn AskpassUi>) -> std::io::Result<Self> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    /// The environment the program needs to reach this endpoint.
    pub fn env(&self) -> [(String, String); 2] {
        let (s, t) = env_names();
        [
            (s, self.socket.display().to_string()),
            (t, hex(&self.token)),
        ]
    }
}

impl Drop for AskpassServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

#[cfg(unix)]
fn serve(
    listener: &std::os::unix::net::UnixListener,
    token: &[u8; 32],
    program: &str,
    ui: &dyn AskpassUi,
    stop: &AtomicBool,
) {
    let mut served = 0;
    while !stop.load(Ordering::SeqCst) && served < MAX_PROMPTS {
        match listener.accept() {
            Ok((stream, _)) => {
                served += 1;
                let _ = serve_one(stream, token, program, ui);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    }
}

#[cfg(unix)]
fn serve_one(
    mut s: std::os::unix::net::UnixStream,
    token: &[u8; 32],
    program: &str,
    ui: &dyn AskpassUi,
) -> std::io::Result<()> {
    s.set_nonblocking(false)?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let cred = rustix::net::sockopt::socket_peercred(&s)?;
    if cred.uid != rustix::process::getuid() {
        return Ok(());
    }
    let mut got = [0u8; 32];
    s.read_exact(&mut got)?;
    if !same(&got, token) {
        return Ok(());
    }
    let mut kind = [0u8; 1];
    s.read_exact(&mut kind)?;
    let Some(kind) = AskKind::from_byte(kind[0]) else {
        return Ok(());
    };
    let text = read_str(&mut s, MAX_PROMPT)?;
    let answer = ui.ask(&AskRequest {
        program: program.to_owned(),
        text,
        kind,
    });
    let mut out = Vec::new();
    match answer {
        Some(a) if a.len() <= MAX_ANSWER => {
            out.push(0);
            write_str(&mut out, &a)?;
        }
        _ => {
            out.push(1);
            write_str(&mut out, "")?;
        }
    }
    s.write_all(&out)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct Fixed(Option<String>, std::sync::Mutex<Vec<AskRequest>>);
    impl AskpassUi for Fixed {
        fn ask(&self, r: &AskRequest) -> Option<String> {
            self.1.lock().unwrap().push(r.clone());
            self.0.clone()
        }
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("askpass-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn answers_only_the_token_holder() {
        let base = dir("a");
        let ui = Arc::new(Fixed(Some("pw".into()), Default::default()));
        let server = AskpassServer::start(&base, "ssh-keygen", ui.clone()).unwrap();
        let [(_, sock), (_, tok)] = server.env();
        let token = unhex(&tok).unwrap();
        let got = ask_over(Path::new(&sock), &token, AskKind::Text, "Passphrase:").unwrap();
        assert_eq!(got.as_deref(), Some("pw"));
        let seen = ui.1.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].program, "ssh-keygen");
        assert_eq!(seen[0].text, "Passphrase:");
        // A wrong token gets no answer (the connection is closed).
        let mut bad = token;
        bad[0] ^= 1;
        assert!(ask_over(Path::new(&sock), &bad, AskKind::Text, "x").is_err());
        assert_eq!(ui.1.lock().unwrap().len(), 1);
        // The directory is private and goes away with the server.
        use std::os::unix::fs::PermissionsExt;
        let d = Path::new(&sock).parent().unwrap().to_path_buf();
        assert_eq!(
            std::fs::metadata(&d).unwrap().permissions().mode() & 0o777,
            0o700
        );
        drop(server);
        assert!(!d.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cancel_and_kinds() {
        let base = dir("b");
        let ui = Arc::new(Fixed(None, Default::default()));
        let server = AskpassServer::start(&base, "ssh", ui.clone()).unwrap();
        let [(_, sock), (_, tok)] = server.env();
        let token = unhex(&tok).unwrap();
        let got = ask_over(Path::new(&sock), &token, AskKind::Confirm, "Allow?").unwrap();
        assert_eq!(got, None);
        assert_eq!(ui.1.lock().unwrap()[0].kind, AskKind::Confirm);
        assert_eq!(AskKind::from_env(Some("none")), AskKind::Notice);
        assert!(
            AskRequest {
                program: "ssh".into(),
                text: "Are you sure you want to continue connecting (yes/no/[fingerprint])? "
                    .into(),
                kind: AskKind::Text
            }
            .is_host_key()
        );
        drop(server);
        let _ = std::fs::remove_dir_all(&base);
    }
}
