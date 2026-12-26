//! Argument rules for the programs the broker spawns (spec 8.3, 12.1; ADR
//! 0114 and its amendment). A program without rules here cannot be spawned
//! at all, whatever the manifest asks for.
//!
//! Arguments are parsed the way each program's `getopt` reads them
//! (clusters such as `-vF file`, values attached or separate), so a
//! forbidden option cannot hide inside a cluster. Every path argument is
//! checked through the same file policy as `fs.open`: a configuration,
//! key or log file must be inside the plugin's `fs.read` grants (files the
//! program writes: `fs.write`).
//!
//! The `-o` options are a refuse list, checked against the options of
//! OpenSSH's `ssh_config(5)` page (<https://man.openbsd.org/ssh_config>)
//! as it was on 2026-12-26: every option there that names a program or a
//! file to run or load, or makes ssh run something, is on it (the test
//! `every_option_that_can_run_something_is_refused` names them). An option
//! a later OpenSSH adds passes until it is added here.
//!
//! **ssh**: refused: `-o` with `ProxyCommand`, `LocalCommand`,
//! `PermitLocalCommand`, `KnownHostsCommand`, `Match`, `Host`, `Include`,
//! `PKCS11Provider` (and its old name `SmartcardDevice`),
//! `SecurityKeyProvider`, `XAuthLocation`, `EnableSSHKeysign`,
//! `HostbasedAuthentication` (both run `ssh-keysign`) and
//! `EnableEscapeCommandline` other than `no`, forwarding and
//! listening options (`LocalForward`, `RemoteForward`, `DynamicForward`,
//! `GatewayPorts`, `Tunnel`, `TunnelDevice`, `ProxyUseFdpass`), connection
//! sharing (`ControlMaster`, `ControlPersist`) and `ForkAfterAuthentication`,
//! agent and X11 forwarding, `IdentityAgent` (the host decides the agent),
//! and `StrictHostKeyChecking` other than `yes`/`ask` (known hosts are
//! never accepted automatically, spec 12.1; so `VerifyHostKeyDNS` other
//! than `no`/`ask`, `UpdateHostKeys` other than `no`/`ask` and
//! `NoHostAuthenticationForLocalhost` other than `no` are refused too); a
//! `ProxyJump` that is no plain list of hosts (as for `-J`); the flags `-f`, `-M`, `-L`,
//! `-R`, `-D`, `-w`, `-I`, `-A`, `-X`, `-Y`, `-O`; `-F` outside `fs.read`,
//! `-E` outside `fs.write`, `-S` (and `ControlPath`) outside the runtime
//! directory; `%` and `$` in path values (ssh expands tokens and
//! variables there). The destination must follow `--` (after which ssh
//! parses no options); words after it are the remote command.
//!
//! **ssh-keygen**: key generation (`-t`, `-b`, `-C`, `-N`, `-a`, FIDO `-O`
//! options), fingerprints (`-l`, `-E`), public key (`-y`), known-hosts
//! find, remove and hash (`-F`, `-R`, `-H`), passphrase and comment
//! changes (`-p`, `-P`, `-c`), conversions (`-e`, `-i`, `-m`); every mode
//! names its file with `-f` (inside `fs.write` when the mode writes,
//! including `<file>.pub` for generation; `fs.read` otherwise). Refused:
//! providers (`-w`, `-D`), signing and certificates (`-Y`, `-s`, `-I`,
//! `-n`, `-V`, `-z`, `-h`, `-U`), host keys (`-A`), resident-key download
//! (`-K`), moduli (`-M`), and positional arguments.
//!
//! **ssh-add**: list (`-l`, `-L`, `-E`), add and delete keys (files in
//! `fs.read`), `-D`, `-t`, `-c`, `-k`, `-q`, `-v`, `-T`. Refused: PKCS#11
//! and security-key providers (`-s`, `-e`, `-S`), lock and unlock (`-x`,
//! `-X`), resident keys (`-K`), destination constraints (`-h`, `-H`).

use std::path::Path;

use crabitty_plugin_rpc::api::WitError;

/// How paths in arguments are checked (the broker's file policy).
pub struct PathRules<'a> {
    /// A path the program will read.
    pub read: &'a dyn Fn(&str) -> Result<(), WitError>,
    /// A path the program will write.
    pub write: &'a dyn Fn(&str) -> Result<(), WitError>,
    /// The runtime directory for control sockets (`-S`), if any.
    pub runtime_dir: Option<&'a Path>,
}

impl std::fmt::Debug for PathRules<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PathRules").finish_non_exhaustive()
    }
}

/// Programs with argument rules.
pub const PROGRAMS: &[&str] = &["ssh", "ssh-keygen", "ssh-add"];

fn invalid(m: impl Into<String>) -> WitError {
    WitError::Invalid(m.into())
}

/// Checks `args` for `program`.
pub fn check(program: &str, args: &[String], paths: &PathRules<'_>) -> Result<(), WitError> {
    for a in args {
        if a.contains('\0') || a.chars().any(|c| c.is_control() && c != '\t') {
            return Err(invalid("control characters in an argument"));
        }
    }
    match program {
        "ssh" => ssh(args, paths),
        "ssh-keygen" => ssh_keygen(args, paths),
        "ssh-add" => ssh_add(args, paths),
        other => Err(WitError::Unsupported(format!(
            "no argument rules for {other}"
        ))),
    }
}

/// One parsed option: the letter and its value.
type Opt = (char, Option<String>);

/// getopt over `args` with `spec` (letters, `:` after those taking a
/// value). Returns the options and the index of the first operand; `--`
/// ends options and is consumed (`terminated`).
fn getopt(spec: &str, args: &[String]) -> Result<(Vec<Opt>, usize, bool), WitError> {
    let takes = |c: char| -> Option<bool> {
        let i = spec.find(c)?;
        Some(spec[i + c.len_utf8()..].starts_with(':'))
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            return Ok((out, i + 1, true));
        }
        if !a.starts_with('-') || a == "-" {
            return Ok((out, i, false));
        }
        let chars: Vec<char> = a.chars().skip(1).collect();
        let mut j = 0;
        while j < chars.len() {
            let c = chars[j];
            if c == ':' {
                return Err(invalid("unknown option -:"));
            }
            match takes(c) {
                None => return Err(invalid(format!("unknown option -{c}"))),
                Some(false) => out.push((c, None)),
                Some(true) => {
                    let rest: String = chars[j + 1..].iter().collect();
                    let v = if rest.is_empty() {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or_else(|| invalid(format!("-{c} needs a value")))?
                    } else {
                        rest
                    };
                    out.push((c, Some(v)));
                    break;
                }
            }
            j += 1;
        }
        i += 1;
    }
    Ok((out, i, false))
}

/// A path value ssh would expand: no tokens, no variables.
fn plain_path(v: &str) -> Result<&str, WitError> {
    if v.contains('%') || v.contains('$') {
        return Err(invalid("tokens and variables are not allowed in paths"));
    }
    Ok(v)
}

/// Jump hosts, `[user@]host[:port]` separated by commas: ssh hands them to
/// another ssh through a shell.
fn jump_hosts(v: &str) -> Result<(), WitError> {
    if v.starts_with('-')
        || !v
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@.:_,[]-".contains(c))
    {
        return Err(invalid("bad jump host"));
    }
    Ok(())
}

fn in_runtime_dir(v: &str, paths: &PathRules<'_>) -> Result<(), WitError> {
    let v = plain_path(v)?;
    let ok = paths.runtime_dir.is_some_and(|d| {
        let p = crate::service_fs::normalise(Path::new(v));
        Path::new(v).is_absolute() && p.starts_with(d) && p != d
    });
    if ok {
        Ok(())
    } else {
        Err(invalid("control sockets only in the runtime directory"))
    }
}

const SSH_SPEC: &str = "1246ab:c:e:fgi:kl:m:no:p:qstvxAB:CD:E:F:GI:J:KL:MNO:P:Q:R:S:TVw:W:XYy";

fn ssh(args: &[String], paths: &PathRules<'_>) -> Result<(), WitError> {
    let (opts, first, terminated) = getopt(SSH_SPEC, args)?;
    for (c, v) in &opts {
        let v = v.as_deref().unwrap_or("");
        match c {
            'f' | 'M' | 'L' | 'R' | 'D' | 'w' | 'I' | 'A' | 'X' | 'Y' | 'O' => {
                return Err(invalid(format!("ssh -{c} is not allowed")));
            }
            'F' | 'i' => (paths.read)(plain_path(v)?)?,
            'E' => (paths.write)(plain_path(v)?)?,
            'S' => {
                if v != "none" {
                    in_runtime_dir(v, paths)?;
                }
            }
            'J' => jump_hosts(v)?,
            'o' => ssh_option(v, paths)?,
            _ => {}
        }
    }
    let operands = &args[first..];
    if operands.is_empty() {
        return Ok(());
    }
    if !terminated {
        return Err(invalid("ssh needs -- before the destination"));
    }
    let dest = &operands[0];
    if dest.is_empty()
        || dest.len() > 255
        || dest.starts_with('-')
        || dest.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid("bad destination"));
    }
    Ok(())
}

/// An `-o Key=Value` / `-o "Key Value"`.
fn ssh_option(v: &str, paths: &PathRules<'_>) -> Result<(), WitError> {
    let v = v.trim();
    let (key, value) = match v.find(|c: char| c == '=' || c.is_whitespace()) {
        Some(i) => (&v[..i], v[i + 1..].trim_start_matches(['=', ' ', '\t'])),
        None => (v, ""),
    };
    // ssh keywords are letters and digits; anything else is not an option
    // ssh knows, so it is refused here rather than passed on.
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(invalid("bad ssh option name"));
    }
    let k = key.to_ascii_lowercase();
    let value_l = value.to_ascii_lowercase();
    let refuse = || Err(invalid(format!("ssh option {key} is not allowed")));
    match k.as_str() {
        "proxycommand"
        | "localcommand"
        | "permitlocalcommand"
        | "knownhostscommand"
        | "match"
        | "host"
        | "include"
        | "pkcs11provider"
        | "smartcarddevice"
        | "securitykeyprovider"
        | "xauthlocation"
        | "localforward"
        | "remoteforward"
        | "dynamicforward"
        | "gatewayports"
        | "tunnel"
        | "tunneldevice"
        | "proxyusefdpass"
        | "controlpersist"
        | "forkafterauthentication"
        | "identityagent"
        | "forwardx11trusted" => refuse(),
        // The first three can be switched off, not on. `ssh-keysign` is the
        // program the next two run; the command line of the escape
        // character runs commands.
        "forwardagent"
        | "forwardx11"
        | "controlmaster"
        | "enablesshkeysign"
        | "hostbasedauthentication"
        | "enableescapecommandline"
        | "nohostauthenticationforlocalhost" => {
            if value_l == "no" {
                Ok(())
            } else {
                refuse()
            }
        }
        "stricthostkeychecking" => {
            if value_l == "yes" || value_l == "ask" {
                Ok(())
            } else {
                refuse()
            }
        }
        // `yes` would trust, or write down, host keys nobody accepted.
        "verifyhostkeydns" | "updatehostkeys" => {
            if value_l == "no" || value_l == "ask" {
                Ok(())
            } else {
                refuse()
            }
        }
        "proxyjump" => jump_hosts(value),
        "controlpath" => {
            if value_l == "none" {
                Ok(())
            } else {
                in_runtime_dir(value, paths)
            }
        }
        // `IdentityFile2` is an old name of `IdentityFile`.
        "identityfile"
        | "identityfile2"
        | "certificatefile"
        | "globalknownhostsfile"
        | "revokedhostkeys" => {
            for p in value.split_whitespace() {
                if !p.eq_ignore_ascii_case("none") {
                    (paths.read)(plain_path(p)?)?;
                }
            }
            Ok(())
        }
        "userknownhostsfile" => {
            for p in value.split_whitespace() {
                if !p.eq_ignore_ascii_case("none") {
                    (paths.write)(plain_path(p)?)?;
                }
            }
            Ok(())
        }
        "" => Err(invalid("empty ssh option")),
        _ => Ok(()),
    }
}

const KEYGEN_SPEC: &str = "ABHKLQUXceghiklopquvyC:D:E:F:I:M:N:O:P:R:V:Y:Z:a:b:f:g:j:m:n:r:s:t:w:z:";

fn ssh_keygen(args: &[String], paths: &PathRules<'_>) -> Result<(), WitError> {
    let (opts, first, _) = getopt(KEYGEN_SPEC, args)?;
    if first < args.len() {
        return Err(invalid("ssh-keygen takes no operands here"));
    }
    let mut file = None;
    let mut writes = false;
    let mut generates = false;
    let mut backup = false;
    for (c, v) in &opts {
        let v = v.as_deref().unwrap_or("");
        match c {
            'f' => file = Some(plain_path(v)?.to_owned()),
            't' => {
                if !matches!(v, "ed25519" | "ed25519-sk" | "ecdsa" | "ecdsa-sk" | "rsa") {
                    return Err(invalid("unsupported key type"));
                }
                generates = true;
            }
            // `-R` and `-H` move the original to `<file>.old` beside the
            // file (ssh-keygen(1) for `-H`; observed for `-R` with OpenSSH
            // 10.6p1), which must be inside the grants too.
            'R' | 'H' => {
                writes = true;
                backup = true;
            }
            'p' | 'c' => writes = true,
            'O' => {
                let ok = matches!(v, "resident" | "verify-required" | "no-touch-required")
                    || v.strip_prefix("application=").is_some_and(|a| {
                        a.starts_with("ssh:") && a.chars().all(|c| c.is_ascii_graphic())
                    })
                    || v.strip_prefix("user=")
                        .is_some_and(|u| u.len() <= 64 && u.chars().all(|c| c.is_ascii_graphic()));
                if !ok {
                    return Err(invalid("ssh-keygen -O option not allowed"));
                }
            }
            'b' | 'C' | 'N' | 'P' | 'a' | 'E' | 'm' | 'F' | 'l' | 'y' | 'e' | 'i' | 'q' | 'v'
            | 'L' => {}
            other => return Err(invalid(format!("ssh-keygen -{other} is not allowed"))),
        }
    }
    let file = file.ok_or_else(|| invalid("ssh-keygen needs -f"))?;
    if generates {
        (paths.write)(&file)?;
        (paths.write)(&format!("{file}.pub"))?;
    } else if writes {
        (paths.write)(&file)?;
        if backup {
            (paths.write)(&format!("{file}.old"))?;
        }
    } else {
        (paths.read)(&file)?;
    }
    Ok(())
}

const ADD_SPEC: &str = "vkKlLcdDTxXE:e:h:H:M:m:qs:S:Ct:";

fn ssh_add(args: &[String], paths: &PathRules<'_>) -> Result<(), WitError> {
    let (opts, first, _) = getopt(ADD_SPEC, args)?;
    for (c, _) in &opts {
        match c {
            'l' | 'L' | 'E' | 'd' | 'D' | 't' | 'c' | 'k' | 'q' | 'v' | 'T' | 'C' => {}
            other => return Err(invalid(format!("ssh-add -{other} is not allowed"))),
        }
    }
    for f in &args[first..] {
        if f.starts_with('-') && first > 0 && args[first - 1] != "--" {
            return Err(invalid("bad key file"));
        }
        (paths.read)(plain_path(f)?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules_check(program: &str, args: &[&str]) -> Result<(), WitError> {
        let read = |p: &str| {
            if p.starts_with("~/.ssh/") || p.starts_with("/home/u/.ssh/") {
                Ok(())
            } else {
                Err(WitError::Denied("fs.read".into()))
            }
        };
        let write = |p: &str| {
            if p.starts_with("~/.ssh/") {
                Ok(())
            } else {
                Err(WitError::Denied("fs.write".into()))
            }
        };
        let rules = PathRules {
            read: &read,
            write: &write,
            runtime_dir: Some(Path::new(RUNTIME_DIR)),
        };
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        check(program, &args, &rules)
    }

    /// The runtime directory the rules allow control sockets in: an
    /// absolute path on the platform the test runs on.
    const RUNTIME_DIR: &str = if cfg!(windows) {
        r"C:\run\app"
    } else {
        "/run/user/1000/app"
    };

    /// The ssh argument matrix (spec 8.3, 12.1).
    #[test]
    fn ssh_matrix() {
        let sep = std::path::MAIN_SEPARATOR;
        let socket = format!("{RUNTIME_DIR}{sep}cm-1");
        let escape = format!("{RUNTIME_DIR}{sep}..{sep}..{sep}x");
        let ok: &[&[&str]] = &[
            &["-G", "--", "web1"],
            &["-V"],
            &["-Q", "key"],
            &["-o", "BatchMode=yes", "-G", "--", "web1"],
            &["-oConnectTimeout=5", "--", "user@web1", "uptime"],
            &["-F", "~/.ssh/config", "-G", "--", "web1"],
            &["-vF", "~/.ssh/config", "--", "web1"],
            &["-i", "~/.ssh/id_ed25519", "--", "web1"],
            &["-o", "StrictHostKeyChecking=ask", "--", "web1"],
            &["-o", "StrictHostKeyChecking yes", "--", "web1"],
            &["-o", "ForwardAgent=no", "--", "web1"],
            &["-o", "ControlPath=none", "--", "web1"],
            &["-S", socket.as_str(), "--", "web1"],
            &["-J", "jump@bastion:22", "--", "web1"],
            &["-o", "ProxyJump=jump@bastion:22,b2", "--", "web1"],
            &["-o", "ProxyJump=none", "--", "web1"],
            &["-o", "UpdateHostKeys=no", "--", "web1"],
            &["-o", "HostbasedAuthentication=no", "--", "web1"],
            &["-p", "2222", "-l", "root", "--", "web1"],
            &["--", "ssh://web1:22"],
        ];
        for a in ok {
            assert_eq!(rules_check("ssh", a), Ok(()), "{a:?}");
        }
        let refused: &[&[&str]] = &[
            &["-o", "ProxyCommand=nc %h %p", "--", "web1"],
            &["-oProxyCommand=sh -c x", "--", "web1"],
            &["-o", "proxycommand nc x 1", "--", "web1"],
            &["-o", "LocalCommand=touch /tmp/x", "--", "web1"],
            &["-o", "PermitLocalCommand=yes", "--", "web1"],
            &["-o", "KnownHostsCommand=/bin/x", "--", "web1"],
            &["-o", "Match exec true", "--", "web1"],
            &["-o", "Include /tmp/evil", "--", "web1"],
            &["-o", "PKCS11Provider=/tmp/evil.so", "--", "web1"],
            &["-o", "SecurityKeyProvider=/tmp/evil.so", "--", "web1"],
            &["-o", "XAuthLocation=/tmp/x", "--", "web1"],
            &["-o", "LocalForward=8080 localhost:80", "--", "web1"],
            &["-o", "DynamicForward=1080", "--", "web1"],
            &["-o", "RemoteForward=80 localhost:80", "--", "web1"],
            &["-o", "ControlMaster=auto", "--", "web1"],
            &["-o", "ControlPersist=yes", "--", "web1"],
            &["-o", "ControlPath=/tmp/cm", "--", "web1"],
            &["-o", "ForwardAgent=yes", "--", "web1"],
            &["-o", "ForwardX11=yes", "--", "web1"],
            &["-o", "IdentityAgent=/tmp/agent", "--", "web1"],
            &["-o", "StrictHostKeyChecking=no", "--", "web1"],
            &["-o", "StrictHostKeyChecking=accept-new", "--", "web1"],
            &["-o", "UserKnownHostsFile=/tmp/kh", "--", "web1"],
            &["-o", "IdentityFile=%d/.ssh/x", "--", "web1"],
            &["-o", "IdentityFile=${HOME}/x", "--", "web1"],
            &["-o", "ForkAfterAuthentication=yes", "--", "web1"],
            &["-F", "/tmp/evil_config", "--", "web1"],
            &["-vF/tmp/evil_config", "--", "web1"],
            &["-E", "/etc/passwd", "--", "web1"],
            &["-S", "/tmp/cm", "--", "web1"],
            &["-S", escape.as_str(), "--", "web1"],
            &["-L", "8080:localhost:80", "--", "web1"],
            &["-vL8080:localhost:80", "--", "web1"],
            &["-D", "1080", "--", "web1"],
            &["-R", "80:localhost:80", "--", "web1"],
            &["-f", "--", "web1"],
            &["-M", "--", "web1"],
            &["-A", "--", "web1"],
            &["-X", "--", "web1"],
            &["-I", "/tmp/pkcs.so", "--", "web1"],
            &["-w", "0:0", "--", "web1"],
            &["-O", "exit", "--", "web1"],
            &["web1"],
            &["-G", "web1", "-oProxyCommand=x"],
            &["--", "-oProxyCommand=x"],
            &["--", "web 1"],
            &["--", ""],
            &["-J", "-oProxyCommand=x", "--", "web1"],
            &["-Z", "--", "web1"],
            &["-o"],
            &["-G", "--", "web1\n"],
        ];
        for a in refused {
            assert!(rules_check("ssh", a).is_err(), "{a:?} was allowed");
        }
    }

    /// Every option of the `ssh_config` page that names a program or a file
    /// to run or load, or that makes ssh run something, is refused, in any
    /// case and in both ways of writing it. Broken, a plugin that may run
    /// ssh could have it run any program as the user.
    #[test]
    fn every_option_that_can_run_something_is_refused() {
        for (option, value) in [
            ("ProxyCommand", "sh -c x"),
            ("LocalCommand", "touch /tmp/x"),
            ("PermitLocalCommand", "yes"),
            ("KnownHostsCommand", "/bin/x"),
            ("Match", "exec true"),
            ("Match", "localnetwork 10.0.0.0/8 exec true"),
            ("Host", "*"),
            ("Include", "/tmp/evil"),
            ("PKCS11Provider", "/tmp/evil.so"),
            ("SmartcardDevice", "/tmp/evil.so"),
            ("SecurityKeyProvider", "/tmp/evil.so"),
            ("XAuthLocation", "/tmp/x"),
            ("EnableSSHKeysign", "yes"),
            ("HostbasedAuthentication", "yes"),
            ("EnableEscapeCommandline", "yes"),
            ("ProxyUseFdpass", "yes"),
            // Reaches a shell's command line.
            ("ProxyJump", "a;touch /tmp/x"),
            ("ProxyJump", "$(id)"),
            ("ProxyJump", "-oProxyCommand=x"),
            // Trusts or writes down a host key nobody accepted.
            ("VerifyHostKeyDNS", "yes"),
            ("UpdateHostKeys", "yes"),
            ("NoHostAuthenticationForLocalhost", "yes"),
            // An old name of an option whose file is checked.
            ("IdentityFile2", "/tmp/key"),
        ] {
            for name in [
                option.to_owned(),
                option.to_ascii_lowercase(),
                option.to_ascii_uppercase(),
            ] {
                for o in [format!("{name}={value}"), format!("{name} {value}")] {
                    let r = rules_check("ssh", &["-o", &o, "--", "web1"]);
                    assert!(r.is_err(), "{o} was allowed");
                    let r = rules_check("ssh", &[&format!("-o{o}"), "--", "web1"]);
                    assert!(r.is_err(), "-o{o} was allowed");
                }
            }
        }
    }

    #[test]
    fn keygen_and_add() {
        let ok: &[&[&str]] = &[
            &[
                "-t",
                "ed25519",
                "-f",
                "~/.ssh/id_new",
                "-C",
                "me@host",
                "-N",
                "",
            ],
            &["-t", "ed25519-sk", "-O", "resident", "-f", "~/.ssh/id_sk"],
            &["-l", "-f", "~/.ssh/id_ed25519.pub"],
            &["-lf", "~/.ssh/id_ed25519.pub"],
            &["-R", "web1", "-f", "~/.ssh/known_hosts"],
            &["-F", "web1", "-f", "~/.ssh/known_hosts"],
            &["-y", "-f", "~/.ssh/id_ed25519"],
        ];
        for a in ok {
            assert_eq!(rules_check("ssh-keygen", a), Ok(()), "{a:?}");
        }
        let refused: &[&[&str]] = &[
            &["-t", "ed25519", "-f", "/tmp/k"],
            &["-t", "ed25519"],
            &["-t", "dsa", "-f", "~/.ssh/k"],
            &["-w", "/tmp/evil.so", "-t", "ed25519-sk", "-f", "~/.ssh/k"],
            &["-D", "/tmp/pkcs.so"],
            &["-Y", "sign", "-n", "file", "-f", "~/.ssh/id"],
            &["-s", "~/.ssh/ca", "-I", "x", "~/.ssh/k.pub"],
            &["-A"],
            &["-K"],
            &[
                "-O",
                "write-attestation=/tmp/x",
                "-t",
                "ed25519-sk",
                "-f",
                "~/.ssh/k",
            ],
            &["-l", "-f", "/etc/shadow"],
            &["-l", "-f", "~/.ssh/k", "extra"],
        ];
        for a in refused {
            assert!(rules_check("ssh-keygen", a).is_err(), "{a:?} was allowed");
        }
        assert_eq!(rules_check("ssh-add", &["-l"]), Ok(()));
        assert_eq!(rules_check("ssh-add", &["-L"]), Ok(()));
        assert_eq!(rules_check("ssh-add", &["~/.ssh/id_ed25519"]), Ok(()));
        assert_eq!(
            rules_check("ssh-add", &["-d", "--", "~/.ssh/id_ed25519"]),
            Ok(())
        );
        for a in [
            &["-s", "/tmp/pkcs.so"][..],
            &["-e", "/tmp/pkcs.so"],
            &["-S", "/tmp/sk.so"],
            &["-x"],
            &["-K"],
            &["/tmp/key"],
            &["-h", "web1"],
        ] {
            assert!(rules_check("ssh-add", a).is_err(), "{a:?} was allowed");
        }
        assert!(matches!(
            rules_check("sh", &["-c", "id"]),
            Err(WitError::Unsupported(_))
        ));
    }

    /// `ssh-keygen -R` and `-H` write `<file>.old`: refused unless that
    /// file is writable under the grants as well.
    #[test]
    fn keygen_backup_file_needs_a_grant() {
        let run = |granted: &'static [&'static str], args: &[&str]| {
            let read = |_: &str| Ok(());
            let write = |p: &str| {
                if granted.contains(&p) {
                    Ok(())
                } else {
                    Err(WitError::Denied("fs.write".into()))
                }
            };
            let rules = PathRules {
                read: &read,
                write: &write,
                runtime_dir: None,
            };
            let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            check("ssh-keygen", &args, &rules)
        };
        let only = &["~/.ssh/known_hosts"];
        let both = &["~/.ssh/known_hosts", "~/.ssh/known_hosts.old"];
        for flag in ["-R", "-H"] {
            let mut a = vec![flag];
            if flag == "-R" {
                a.push("web1");
            }
            a.extend(["-f", "~/.ssh/known_hosts"]);
            assert!(matches!(run(only, &a), Err(WitError::Denied(_))), "{a:?}");
            assert_eq!(run(both, &a), Ok(()), "{a:?}");
        }
    }
}
