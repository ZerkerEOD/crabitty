//! The stderr classifier (ADR 0105; plugins spec 12.1): a data table of
//! stable OpenSSH message prefixes, matched in order, first match wins.
//! Captures are checked against strict shapes (a fingerprint is
//! `SHA256:` and 43 base64 characters, a host is host-name characters, a
//! line number is digits), so text a server or a hostile file put into
//! stderr is never echoed as a capture. A result that matches no row keeps
//! a sanitised, clipped excerpt for the user ("text from ssh"); a matched
//! one keeps nothing of the raw text.
//!
//! The messages were observed with OpenSSH 10.6p1 on Linux (the end to end
//! test reproduces the host-key rows against a local `sshd`); Windows
//! wordings that differ (the resolver's) are separate needles. Rows carry
//! the platforms and the first version they were checked with; older
//! Win32-OpenSSH fixtures are owner-verified (the owner's Phase 4 Windows
//! checklist).

/// What kind of failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    /// The server's host key.
    HostKey,
    /// Authentication.
    Auth,
    /// Network and name resolution.
    Network,
    /// The local configuration or keys.
    Local,
}

/// One row of the table.
#[derive(Clone, Copy, Debug)]
pub struct Rule {
    /// Stable id (`hostkey.changed`).
    pub id: &'static str,
    /// Family.
    pub family: Family,
    /// The row matches when any line contains one of these.
    pub needles: &'static [&'static str],
    /// Title for the user.
    pub title: &'static str,
    /// What to do, for the user.
    pub advice: &'static str,
    /// Platforms the wording was checked on.
    pub platforms: &'static str,
    /// First OpenSSH version checked.
    pub since: &'static str,
}

/// The table, in match order.
pub const RULES: &[Rule] = &[
    Rule {
        id: "hostkey.changed",
        family: Family::HostKey,
        needles: &["REMOTE HOST IDENTIFICATION HAS CHANGED"],
        title: "The host's key has changed",
        advice: "The server presented a different key than the one recorded. This can mean an attack. Check the new fingerprint with the server's administrator before removing the old key.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "hostkey.revoked",
        family: Family::HostKey,
        needles: &["REVOKED HOST KEY DETECTED"],
        title: "The host's key is revoked",
        advice: "The key the server presented is on the revoked list. Do not connect; contact the server's administrator.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "hostkey.unknown",
        family: Family::HostKey,
        needles: &["host key is known for", "Host key verification failed"],
        title: "The host's key is not known yet",
        advice: "Connect once in a terminal tab and compare the fingerprint ssh shows with the one the server's administrator gave you before accepting it.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "auth.too_many",
        family: Family::Auth,
        needles: &["Too many authentication failures"],
        title: "Too many keys were offered",
        advice: "The server stopped after too many attempts. Set IdentitiesOnly yes and one IdentityFile for this host.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "auth.agent_refused",
        family: Family::Auth,
        needles: &["agent refused operation"],
        title: "The SSH agent refused to sign",
        advice: "The agent holding the key refused to use it. It may be locked, a confirmation may have been declined, or a security key was not touched. Unlock the agent or touch the key, then try again.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "auth.denied",
        family: Family::Auth,
        needles: &["Permission denied ("],
        title: "The server refused the login",
        advice: "Check the user name and that the server knows your public key.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "key.unprotected",
        family: Family::Local,
        needles: &["UNPROTECTED PRIVATE KEY FILE", "bad permissions"],
        title: "A private key file is readable by others",
        advice: "ssh ignores a private key that other users can read. Restrict its permissions to your user.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "key.passphrase",
        family: Family::Local,
        needles: &["incorrect passphrase supplied"],
        title: "The key's passphrase was not accepted",
        advice: "The passphrase entered does not unlock the key.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "config.bad",
        family: Family::Local,
        needles: &[
            "Bad configuration option",
            "bad configuration options",
            "Unsupported option",
        ],
        title: "ssh rejects the configuration",
        advice: "A line of the configuration is not understood by this ssh. Fix or remove it.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "dns.failed",
        family: Family::Network,
        needles: &["Could not resolve hostname", "No such host is known"],
        title: "The host name could not be resolved",
        advice: "Check the host name, your network and your DNS or VPN.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "net.timeout",
        family: Family::Network,
        needles: &[
            "Connection timed out",
            "Operation timed out",
            "timed out during banner exchange",
        ],
        title: "The connection timed out",
        advice: "The host did not answer. Check that it is up, the port, and any firewall or VPN.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "net.refused",
        family: Family::Network,
        needles: &["Connection refused"],
        title: "The connection was refused",
        advice: "Nothing listens on that port, or a firewall rejects it. Check the port.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "net.unreachable",
        family: Family::Network,
        needles: &["Network is unreachable", "No route to host"],
        title: "The host is unreachable",
        advice: "There is no route to the host. Check your network or VPN.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "kex.negotiate",
        family: Family::Network,
        needles: &["Unable to negotiate with"],
        title: "No common algorithm with the server",
        advice: "The server only offers algorithms this ssh no longer allows. Ask the server's administrator to update it.",
        platforms: "linux windows",
        since: "8.1",
    },
    Rule {
        id: "net.closed",
        family: Family::Network,
        needles: &[
            "Connection closed by",
            "Connection reset by",
            "kex_exchange_identification",
        ],
        title: "The server closed the connection",
        advice: "The server ended the connection before login. It may limit connections, block your address, or not be an SSH server on that port.",
        platforms: "linux windows",
        since: "8.1",
    },
];

/// Values captured from stderr, each shape-checked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Captures {
    /// `SHA256:` fingerprint of the key the server sent.
    pub new_fingerprint: Option<String>,
    /// Its key type (`ED25519`).
    pub key_type: Option<String>,
    /// `known_hosts` file and line (from 1) of the offending entry.
    pub offending: Option<(String, usize)>,
    /// The host as ssh named it (`[127.0.0.1]:2222`).
    pub host: Option<String>,
    /// Authentication methods the server offered.
    pub methods: Option<String>,
    /// Configuration file and line ssh complained about.
    pub config_at: Option<(String, usize)>,
}

/// The classifier's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnosis {
    /// The matched row; `None` if no row matched.
    pub rule: Option<&'static Rule>,
    /// Captured values.
    pub captures: Captures,
    /// For an unmatched result: a sanitised excerpt (at most 20 lines,
    /// 2 KiB), shown as "text from ssh".
    pub excerpt: Option<String>,
}

impl PartialEq for Rule {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for Rule {}

impl Diagnosis {
    /// The row id, or `unknown`.
    pub fn id(&self) -> &'static str {
        self.rule.map_or("unknown", |r| r.id)
    }

    /// What went wrong, in a few words ("The connection timed out").
    pub fn summary(&self) -> &'static str {
        self.rule.map_or("The connection failed", |r| r.title)
    }

    /// A short notification (title, body) that names only the alias the
    /// plugin knows; details stay in the panel.
    pub fn notice(&self, alias: &str) -> (String, String) {
        let what = self.summary();
        let mut c = what.chars();
        let what: String = c
            .next()
            .map(|f| f.to_lowercase().chain(c).collect())
            .unwrap_or_default();
        (
            format!("{alias}: {what}"),
            "The SSH host list has the details.".to_owned(),
        )
    }

    /// The full report for a text panel.
    pub fn report(&self, alias: &str) -> String {
        let mut s = String::new();
        match self.rule {
            Some(r) => {
                s.push_str(&format!("{alias}: {}\n\n{}\n", r.title, r.advice));
            }
            None => s.push_str(&format!(
                "{alias}: ssh failed with a message the SSH manager does not recognise.\n"
            )),
        }
        let c = &self.captures;
        if let Some(h) = &c.host {
            s.push_str(&format!("\nHost as ssh names it: {h}\n"));
        }
        if let Some(fp) = &c.new_fingerprint {
            s.push_str(&format!(
                "Key the server sent: {} {fp}\n",
                c.key_type.as_deref().unwrap_or("")
            ));
        }
        if let Some((f, l)) = &c.offending {
            s.push_str(&format!(
                "Recorded key: {}, line {l}\n",
                crate::ui::show_path(f)
            ));
        }
        if let Some(m) = &c.methods {
            s.push_str(&format!("Methods the server accepts: {m}\n"));
        }
        if let Some((f, l)) = &c.config_at {
            s.push_str(&format!(
                "In your SSH config: {}, line {l}\n",
                crate::ui::show_path(f)
            ));
        }
        if let Some(x) = &self.excerpt {
            s.push_str("\nText from ssh:\n");
            s.push_str(x);
            s.push('\n');
        }
        s
    }
}

/// Largest stderr examined.
pub const MAX_STDERR: usize = 64 << 10;

/// Removes control and bidirectional-formatting characters.
pub fn sanitise(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            !(c.is_control() && c != '\n' && c != '\t'
                || ('\u{202a}'..='\u{202e}').contains(&c)
                || ('\u{2066}'..='\u{2069}').contains(&c)
                || matches!(c, '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{feff}'))
        })
        .collect()
}

fn fingerprint_shape(s: &str) -> Option<String> {
    let body = s.strip_prefix("SHA256:")?;
    let body = body.trim_end_matches('.');
    (body.len() == 43
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/'))
    .then(|| format!("SHA256:{body}"))
}

fn key_type_shape(s: &str) -> Option<String> {
    (!s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then(|| s.to_owned())
}

fn host_shape(s: &str) -> Option<String> {
    (!s.is_empty()
        && s.len() <= 255
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".:-_[]%".contains(&b)))
    .then(|| s.to_owned())
}

fn path_line(s: &str) -> Option<(String, usize)> {
    let (p, l) = s.rsplit_once(':')?;
    let line: usize = l.trim_end_matches('.').parse().ok()?;
    (!p.is_empty() && p.len() <= 4096 && !p.chars().any(char::is_control) && line > 0)
        .then(|| (p.to_owned(), line))
}

/// Classifies ssh's standard error.
pub fn classify(stderr: &[u8]) -> Diagnosis {
    let text = String::from_utf8_lossy(&stderr[..stderr.len().min(MAX_STDERR)]);
    let lines: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).collect();
    let rule = RULES.iter().find(|r| {
        lines
            .iter()
            .any(|l| r.needles.iter().any(|n| l.contains(n)))
    });
    let mut c = Captures::default();
    for (i, l) in lines.iter().enumerate() {
        if let Some(rest) = l.strip_prefix("The fingerprint for the ")
            && let Some(kt) = rest.strip_suffix(" key sent by the remote host is")
        {
            c.key_type = key_type_shape(kt);
            if let Some(next) = lines.get(i + 1) {
                c.new_fingerprint = fingerprint_shape(next.trim());
            }
        }
        if let Some(rest) = l.strip_prefix("Offending ")
            && let Some((kt, loc)) = rest.split_once(" key in ")
        {
            if c.key_type.is_none() {
                c.key_type = key_type_shape(kt);
            }
            c.offending = path_line(loc.trim());
        }
        if let Some(rest) = l.strip_prefix("Host key for ")
            && let Some(h) = rest.split_once(' ').map(|(h, _)| h)
        {
            c.host = host_shape(h);
        }
        if let Some(rest) = l.strip_prefix("No ")
            && let Some((kt, after)) = rest.split_once(" host key is known for ")
        {
            c.key_type = key_type_shape(kt);
            c.host = host_shape(after.split_whitespace().next().unwrap_or(""));
        }
        if let Some(i) = l.find("Permission denied (") {
            let m = &l[i + "Permission denied (".len()..];
            if let Some((methods, _)) = m.split_once(')')
                && methods.len() <= 128
                && methods
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b",-@.".contains(&b))
            {
                c.methods = Some(methods.to_owned());
            }
        }
        if let Some(i) = l.find(": line ") {
            let file = &l[..i];
            let rest = &l[i + ": line ".len()..];
            let num: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(n) = num.parse::<usize>()
                && n > 0
                && !file.is_empty()
                && file.len() <= 4096
                && rest[num.len()..].starts_with(':')
            {
                c.config_at = Some((sanitise(file), n));
            }
        }
    }
    let excerpt = if rule.is_none() {
        let mut x = String::new();
        for l in lines.iter().filter(|l| !l.trim().is_empty()).take(20) {
            let l: String = sanitise(l).chars().take(512).collect();
            if x.len() + l.len() > 2048 {
                break;
            }
            x.push_str(&l);
            x.push('\n');
        }
        (!x.is_empty()).then_some(x)
    } else {
        None
    };
    Diagnosis {
        rule,
        captures: c,
        excerpt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The classifier table against the messages (observed with OpenSSH
    /// 10.6p1 on Linux, and the Windows resolver wording).
    #[test]
    fn table() {
        let cases: &[(&str, &str)] = &[
            (
                "@@@\n@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n",
                "hostkey.changed",
            ),
            (
                "@       WARNING: REVOKED HOST KEY DETECTED!               @\n",
                "hostkey.revoked",
            ),
            (
                "No ED25519 host key is known for [127.0.0.1]:2222 and you have requested strict checking.\nHost key verification failed.\n",
                "hostkey.unknown",
            ),
            ("Host key verification failed.\n", "hostkey.unknown"),
            (
                "u@h: Permission denied (publickey,password).\n",
                "auth.denied",
            ),
            (
                "Received disconnect from 1.2.3.4 port 22:2: Too many authentication failures\n",
                "auth.too_many",
            ),
            (
                "sign_and_send_pubkey: signing failed for ED25519 \"k\" from agent: agent refused operation\nu@h: Permission denied (publickey).\n",
                "auth.agent_refused",
            ),
            (
                "@         WARNING: UNPROTECTED PRIVATE KEY FILE!          @\n",
                "key.unprotected",
            ),
            (
                "Load key \"/k\": incorrect passphrase supplied to decrypt private key\n",
                "key.passphrase",
            ),
            (
                "/home/u/.ssh/config: line 3: Bad configuration option: foo\n/home/u/.ssh/config: terminating, 1 bad configuration options\n",
                "config.bad",
            ),
            (
                "ssh: Could not resolve hostname nowhere.invalid: Name or service not known\n",
                "dns.failed",
            ),
            (
                "ssh: Could not resolve hostname x: Temporary failure in name resolution\n",
                "dns.failed",
            ),
            (
                "ssh: Could not resolve hostname x: No such host is known. \n",
                "dns.failed",
            ),
            (
                "ssh: connect to host 10.0.0.1 port 22: Connection timed out\n",
                "net.timeout",
            ),
            (
                "Connection timed out during banner exchange\n",
                "net.timeout",
            ),
            (
                "ssh: connect to host 127.0.0.1 port 1: Connection refused\n",
                "net.refused",
            ),
            (
                "ssh: connect to host 10.9.9.9 port 22: No route to host\n",
                "net.unreachable",
            ),
            (
                "ssh: connect to host 10.9.9.9 port 22: Network is unreachable\n",
                "net.unreachable",
            ),
            (
                "Unable to negotiate with 1.2.3.4 port 22: no matching host key type found. Their offer: ssh-rsa\n",
                "kex.negotiate",
            ),
            (
                "kex_exchange_identification: read: Connection reset by peer\n",
                "net.closed",
            ),
            ("Connection closed by 1.2.3.4 port 22\n", "net.closed"),
            ("something new from a future ssh\n", "unknown"),
        ];
        for (stderr, id) in cases {
            assert_eq!(classify(stderr.as_bytes()).id(), *id, "{stderr}");
        }
        assert_eq!(RULES.len(), 15);
        let ids: std::collections::BTreeSet<_> = RULES.iter().map(|r| r.id).collect();
        assert_eq!(ids.len(), RULES.len());
    }

    #[test]
    fn host_key_changed_captures() {
        let stderr = b"@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
IT IS POSSIBLE THAT SOMEONE IS DOING SOMETHING NASTY!\n\
The fingerprint for the ED25519 key sent by the remote host is\n\
SHA256:bgag2OkEyxQA+UH9S8SRnh0gebPn94GV0LxFxS5sJ50.\n\
Please contact your system administrator.\n\
Offending ED25519 key in /home/u/.ssh/known_hosts:3\n\
  remove with:\n\
  ssh-keygen -f '/home/u/.ssh/known_hosts' -R '[127.0.0.1]:2222'\n\
Host key for [127.0.0.1]:2222 has changed and you have requested strict checking.\n\
Host key verification failed.\n";
        let d = classify(stderr);
        assert_eq!(d.id(), "hostkey.changed");
        let c = &d.captures;
        assert_eq!(
            c.new_fingerprint.as_deref(),
            Some("SHA256:bgag2OkEyxQA+UH9S8SRnh0gebPn94GV0LxFxS5sJ50")
        );
        assert_eq!(c.key_type.as_deref(), Some("ED25519"));
        assert_eq!(c.offending, Some(("/home/u/.ssh/known_hosts".into(), 3)));
        assert_eq!(c.host.as_deref(), Some("[127.0.0.1]:2222"));
        assert!(d.excerpt.is_none());
        let (title, body) = d.notice("web1");
        assert!(title.contains("web1") && !body.contains("127.0.0.1"));
    }

    #[test]
    fn hostile_captures_are_dropped() {
        let d = classify(
            b"The fingerprint for the ED25519 key sent by the remote host is\nSHA256:<script>\nHost key for evil\x1b[2J has changed\nREMOTE HOST IDENTIFICATION HAS CHANGED\n",
        );
        assert_eq!(d.captures.new_fingerprint, None);
        assert_eq!(d.captures.host, None);
        let d = classify(b"banner \x1b]52;c;AAAA\x07 \xe2\x80\xae text\n");
        let x = d.excerpt.unwrap();
        assert!(!x.contains('\x1b') && !x.contains('\u{202e}'));
        let big = vec![b'a'; 10 << 20];
        assert!(classify(&big).excerpt.unwrap().len() <= 2049);
    }
}
