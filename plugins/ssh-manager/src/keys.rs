//! Keys and agents through the user's own OpenSSH tools (owner spec 5.7,
//! plugins spec 12.1): commands for `ssh-keygen` and `ssh-add` that pass
//! the broker's argument rules, and parsers for what they print. The
//! plugin never reads a private key's contents and never stores a
//! passphrase.
//!
//! **Passphrases** go from the host's askpass dialog straight to
//! `ssh-keygen` (ADR 0105: the broker sets `SSH_ASKPASS` and
//! `SSH_ASKPASS_REQUIRE=force` when the host has a helper). The helper is
//! not built yet and the plugin cannot tell whether it exists, so a key
//! with a passphrase is only generated when [`AskpassSeam::Available`] is
//! known; without it `ssh-keygen` would read an empty passphrase from the
//! missing prompt and write an unencrypted key, so the plugin refuses
//! instead (seam marked for the host: see the spec 12.1 amendment).

use crabitty_plugin_rpc::api::Command;

/// Whether the host has an askpass helper the broker hands to spawned
/// programs. **Seam**: no host advertises it yet, so the service treats it
/// as unavailable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskpassSeam {
    /// The host's dialog will ask (and confirm) the passphrase.
    Available,
    /// No helper: only keys without a passphrase can be generated here.
    Unavailable,
}

/// Key types offered (ed25519 by default; FIDO `-sk` gated by version).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyType {
    /// `ed25519`.
    Ed25519,
    /// `ed25519-sk` (FIDO2).
    Ed25519Sk,
    /// `ecdsa-sk` (FIDO2, for authenticators without ed25519).
    EcdsaSk,
}

impl KeyType {
    /// The `-t` value.
    pub fn name(self) -> &'static str {
        match self {
            Self::Ed25519 => "ed25519",
            Self::Ed25519Sk => "ed25519-sk",
            Self::EcdsaSk => "ecdsa-sk",
        }
    }

    /// From a form value.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ed25519" => Some(Self::Ed25519),
            "ed25519-sk" => Some(Self::Ed25519Sk),
            "ecdsa-sk" => Some(Self::EcdsaSk),
            _ => None,
        }
    }

    /// The default file stem (`~/.ssh/id_<stem>_<name>`).
    pub fn stem(self) -> &'static str {
        match self {
            Self::Ed25519 => "id_ed25519",
            Self::Ed25519Sk => "id_ed25519_sk",
            Self::EcdsaSk => "id_ecdsa_sk",
        }
    }

    /// Whether it needs a FIDO authenticator.
    pub fn is_sk(self) -> bool {
        self != Self::Ed25519
    }
}

/// What the user asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeySpec {
    /// Type.
    pub kind: KeyType,
    /// Name appended to the stem: `[A-Za-z0-9_-]{1,32}`.
    pub name: String,
    /// The key's comment.
    pub comment: String,
    /// Protect the key with a passphrase (asked by the host's dialog).
    pub passphrase: bool,
    /// FIDO: store the key on the authenticator (`-O resident`).
    pub resident: bool,
    /// FIDO: require the PIN (`-O verify-required`).
    pub verify_required: bool,
}

impl KeySpec {
    /// The private key's path (`~/.ssh/id_ed25519_<name>`).
    pub fn path(&self) -> String {
        format!("~/.ssh/{}_{}", self.kind.stem(), self.name)
    }
}

/// Why a key cannot be generated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyError {
    /// A bad name or comment.
    Invalid(String),
    /// A passphrase was asked for and the host cannot ask for it.
    NoAskpass,
    /// FIDO keys need a newer OpenSSH.
    TooOld(String),
}

impl std::fmt::Display for KeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) => f.write_str(m),
            Self::NoAskpass => f.write_str(
                "A passphrase dialog is not available in this version. Create the key without a passphrase, or run ssh-keygen in a terminal.",
            ),
            Self::TooOld(v) => write!(f, "Keys on a security key need a newer OpenSSH than {v}."),
        }
    }
}

/// An OpenSSH version from `ssh -V` (`OpenSSH_10.6p1, ...`,
/// `OpenSSH_for_Windows_9.5p1, ...`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    /// Major.
    pub major: u32,
    /// Minor.
    pub minor: u32,
    /// Win32-OpenSSH.
    pub windows: bool,
}

impl Version {
    /// Parses `ssh -V` output (it prints on standard error).
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let (windows, rest) = if let Some(r) = s.strip_prefix("OpenSSH_for_Windows_") {
            (true, r)
        } else {
            (false, s.strip_prefix("OpenSSH_")?)
        };
        let ver: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let mut it = ver.split('.');
        let major = it.next()?.parse().ok()?;
        let minor = it.next().unwrap_or("0").parse().ok()?;
        Some(Self {
            major,
            minor,
            windows,
        })
    }

    /// FIDO `-sk` keys: 8.2 upstream; Win32-OpenSSH 8.9 (ADR 0104).
    pub fn supports_sk(self) -> bool {
        if self.windows {
            (self.major, self.minor) >= (8, 9)
        } else {
            (self.major, self.minor) >= (8, 2)
        }
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}{}.{}",
            if self.windows { "Windows " } else { "" },
            self.major,
            self.minor
        )
    }
}

/// `ssh -V`.
pub fn version_command() -> Command {
    Command {
        program: "ssh".into(),
        args: vec!["-V".into()],
        timeout_ms: 5_000,
        ..Command::default()
    }
}

fn name_ok(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The `ssh-keygen` command generating `spec`. `version` gates FIDO.
pub fn generate_command(
    spec: &KeySpec,
    askpass: AskpassSeam,
    version: Option<Version>,
) -> Result<Command, KeyError> {
    if !name_ok(&spec.name) {
        return Err(KeyError::Invalid(
            "Use 1 to 32 letters, digits, dashes or underscores.".into(),
        ));
    }
    if spec.comment.len() > 128
        || spec.comment.chars().any(|c| c.is_control())
        || spec.comment.starts_with('-')
    {
        return Err(KeyError::Invalid(
            "Use at most 128 printable characters in the comment.".into(),
        ));
    }
    if spec.passphrase && askpass == AskpassSeam::Unavailable {
        return Err(KeyError::NoAskpass);
    }
    if spec.kind.is_sk() {
        match version {
            Some(v) if v.supports_sk() => {}
            Some(v) => return Err(KeyError::TooOld(v.to_string())),
            None => {
                return Err(KeyError::TooOld(
                    "the installed one, whose version could not be read".into(),
                ));
            }
        }
    }
    let mut args = vec![
        "-q".to_owned(),
        "-t".into(),
        spec.kind.name().into(),
        "-f".into(),
        spec.path(),
        "-C".into(),
        spec.comment.clone(),
    ];
    if spec.kind.is_sk() {
        if spec.resident {
            args.extend(["-O".into(), "resident".into()]);
        }
        if spec.verify_required {
            args.extend(["-O".into(), "verify-required".into()]);
        }
    }
    if !spec.passphrase {
        args.extend(["-N".into(), String::new()]);
    }
    Ok(Command {
        program: "ssh-keygen".into(),
        args,
        // FIDO keys wait for a touch; the askpass prompt for a person.
        timeout_ms: 120_000,
        ..Command::default()
    })
}

/// `ssh-keygen -l -f <file>`: the fingerprint of a public key file.
pub fn fingerprint_command(pub_path: &str) -> Command {
    Command {
        program: "ssh-keygen".into(),
        args: vec!["-l".into(), "-f".into(), pub_path.into()],
        timeout_ms: 5_000,
        ..Command::default()
    }
}

/// `ssh-keygen -R <host> -f <known_hosts>`: the documented way to remove
/// a host's recorded keys (ssh prints it beside a changed key). The host
/// as ssh named it (`[127.0.0.1]:2222` or a name), shape-checked.
pub fn remove_known_host_command(host: &str, known_hosts: &str) -> Option<Command> {
    let ok = !host.is_empty()
        && host.len() <= 255
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".:-_[]%".contains(&b));
    ok.then(|| Command {
        program: "ssh-keygen".into(),
        args: vec!["-R".into(), host.into(), "-f".into(), known_hosts.into()],
        timeout_ms: 10_000,
        ..Command::default()
    })
}

/// One identity listed by `ssh-add -l` or `ssh-keygen -l`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// Bits.
    pub bits: u32,
    /// `SHA256:...`.
    pub fingerprint: String,
    /// The comment (a path or `user@host`), sanitised.
    pub comment: String,
    /// `ED25519`, `ED25519-SK`, ...
    pub key_type: String,
}

/// Parses `<bits> <fingerprint> <comment...> (<TYPE>)` lines.
pub fn parse_identities(out: &[u8]) -> Vec<Identity> {
    let text = String::from_utf8_lossy(&out[..out.len().min(1 << 20)]);
    text.lines()
        .take(1000)
        .filter_map(|l| {
            let l = l.trim();
            let (head, ty) = l.rsplit_once(" (")?;
            let ty = ty.strip_suffix(')')?;
            let mut it = head.splitn(3, ' ');
            let bits = it.next()?.parse().ok()?;
            let fp = it.next()?;
            if !fp.starts_with("SHA256:") && !fp.starts_with("MD5:") {
                return None;
            }
            let comment = crate::classify::sanitise(it.next().unwrap_or(""))
                .chars()
                .take(256)
                .collect();
            Some(Identity {
                bits,
                fingerprint: fp.to_owned(),
                comment,
                key_type: ty.chars().filter(char::is_ascii_graphic).take(32).collect(),
            })
        })
        .collect()
}

/// What `ssh-add -l` said about the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentState {
    /// The agent's identities.
    Keys(Vec<Identity>),
    /// An agent with no identities.
    Empty,
    /// No agent reachable (none running, or not granted).
    NoAgent,
    /// Something else (exit code and sanitised first line).
    Error(String),
}

/// `ssh-add -l`.
pub fn list_agent_command() -> Command {
    Command {
        program: "ssh-add".into(),
        args: vec!["-l".into()],
        timeout_ms: 10_000,
        ..Command::default()
    }
}

/// Interprets `ssh-add -l` (exit 0 keys, 1 no identities, 2 no agent).
pub fn agent_state(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> AgentState {
    match code {
        Some(0) => AgentState::Keys(parse_identities(stdout)),
        Some(1) => AgentState::Empty,
        Some(2) => AgentState::NoAgent,
        _ => AgentState::Error(
            crate::classify::sanitise(String::from_utf8_lossy(stderr).lines().next().unwrap_or(""))
                .chars()
                .take(200)
                .collect(),
        ),
    }
}

/// Agents the plugin knows where to look for (ADR 0104), as paths for
/// `IdentityAgent` (Unix sockets; Windows pipes written `//./pipe/<name>`).
pub fn known_agents(windows: bool) -> Vec<(&'static str, &'static str)> {
    if windows {
        vec![(
            "Windows OpenSSH agent (also 1Password and Bitwarden)",
            "//./pipe/openssh-ssh-agent",
        )]
    } else {
        vec![
            ("1Password", "~/.1password/agent.sock"),
            ("Bitwarden", "~/.bitwarden-ssh-agent.sock"),
            (
                "Bitwarden (Snap)",
                "~/snap/bitwarden/current/.bitwarden-ssh-agent.sock",
            ),
            (
                "Bitwarden (Flatpak)",
                "~/.var/app/com.bitwarden.desktop/data/.bitwarden-ssh-agent.sock",
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keygen_commands() {
        let mut spec = KeySpec {
            kind: KeyType::Ed25519,
            name: "work".into(),
            comment: "me@laptop".into(),
            passphrase: false,
            resident: false,
            verify_required: false,
        };
        let c = generate_command(&spec, AskpassSeam::Unavailable, None).unwrap();
        assert_eq!(
            c.args,
            [
                "-q",
                "-t",
                "ed25519",
                "-f",
                "~/.ssh/id_ed25519_work",
                "-C",
                "me@laptop",
                "-N",
                ""
            ]
        );
        spec.passphrase = true;
        assert_eq!(
            generate_command(&spec, AskpassSeam::Unavailable, None),
            Err(KeyError::NoAskpass)
        );
        let c = generate_command(&spec, AskpassSeam::Available, None).unwrap();
        assert!(!c.args.contains(&"-N".to_owned()));
        spec.kind = KeyType::Ed25519Sk;
        spec.resident = true;
        let old = Version::parse("OpenSSH_for_Windows_8.6p1, LibreSSL 3.4.3").unwrap();
        assert!(matches!(
            generate_command(&spec, AskpassSeam::Available, Some(old)),
            Err(KeyError::TooOld(_))
        ));
        let new = Version::parse("OpenSSH_10.6p1, OpenSSL 4.1.0 23 Oct 2026").unwrap();
        let c = generate_command(&spec, AskpassSeam::Available, Some(new)).unwrap();
        assert!(c.args.windows(2).any(|w| w == ["-O", "resident"]));
        for bad in ["", "a b", "../x", "-x\n", &"x".repeat(33)] {
            spec.name = bad.into();
            assert!(generate_command(&spec, AskpassSeam::Available, Some(new)).is_err());
        }
    }

    #[test]
    fn parses_tool_output() {
        let ids = parse_identities(
            b"256 SHA256:kJZLTDgyyNT5LbQRW7DwF7kbSFWDOFbVymU1a/1A8zY me@host (ED25519)\n3072 SHA256:abc /home/u/.ssh/id_rsa (RSA)\ngarbage\n",
        );
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0].key_type, "ED25519");
        assert_eq!(ids[1].comment, "/home/u/.ssh/id_rsa");
        assert_eq!(agent_state(Some(1), b"", b""), AgentState::Empty);
        assert_eq!(agent_state(Some(2), b"", b""), AgentState::NoAgent);
        assert!(remove_known_host_command("-oX", "~/.ssh/known_hosts").is_none());
        assert_eq!(
            remove_known_host_command("[127.0.0.1]:2222", "~/.ssh/known_hosts")
                .unwrap()
                .args,
            ["-R", "[127.0.0.1]:2222", "-f", "~/.ssh/known_hosts"]
        );
        assert_eq!(
            Version::parse("OpenSSH_9.5p1, x"),
            Some(Version {
                major: 9,
                minor: 5,
                windows: false
            })
        );
        assert!(Version::parse("garbage").is_none());
    }
}
