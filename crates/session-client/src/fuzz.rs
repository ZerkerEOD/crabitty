//! Fuzz target bodies (supporter-services spec 23.4: every new parser of
//! hostile input is fuzzed), shared by the cargo-fuzz binaries in `fuzz/`
//! and the crate's stable replay test over `fuzz/seeds/` and
//! `fuzz/regressions/`. Each body must never panic on any input; the
//! `assert!`s are the properties a finding breaks.

use std::io::{Read, Write};

use crabitty_session_proto::msg::{ControlMsg, DialTarget, InviteVia};
use crabitty_session_proto::{Decoder, Limits, Message, features, text};

use crate::phase6::{INVITATION_URI_MAX, answer, key_id, notice};

/// The daemon's answers to the Phase 6 requests: the first byte picks the
/// request (and whether the asking peer is an admin, and the paths an
/// invitation asked for), the rest is the daemon's byte stream after a
/// hello that granted every feature at 1 MiB frames. Every decoded control
/// message goes through that request's validator and the notice reader;
/// what a validator accepts keeps the promises the wrappers make.
pub fn answers(data: &[u8]) {
    let Some((&sel, rest)) = data.split_first() else {
        return;
    };
    let mut dec = Decoder::new(Limits::default());
    dec.set_features(features::OFFERED);
    dec.set_max_frame(crabitty_session_proto::MAX_MAX_FRAME);
    if dec.push(rest).is_err() {
        return;
    }
    let admin = sel & 0x80 != 0;
    let via = InviteVia {
        tls: sel & 0x40 != 0,
        broker: sel & 0x20 != 0,
    };
    let mut n = 0;
    while let Ok(Some(m)) = dec.next() {
        n += 1;
        if n > 64 {
            return;
        }
        let Message::Control(m) = m else { continue };
        let _ = notice(&m);
        one(sel & 0x1f, m, admin, via);
    }
}

fn one(which: u8, m: ControlMsg, admin: bool, via: InviteVia) {
    match which {
        0 => {
            if let Ok(i) = answer::invitation(m, via) {
                assert!(i.uri.expose().len() <= INVITATION_URI_MAX);
                assert!(!i.uri.expose().contains("&j="));
                assert!(!i.endpoints.is_empty() || i.broker.is_some());
                assert!(via.tls || i.endpoints.is_empty());
                assert!(via.broker || i.broker.is_none());
            }
        }
        1 => {
            if let Ok(p) = answer::paired(m, Some([1; 16]), "host\u{1b}") {
                assert!(text::is_clean(&p.daemon_name, text::HOST_LABEL_MAX));
                assert!(text::is_clean(&p.host_label, text::HOST_LABEL_MAX));
            }
        }
        2 => {
            if let Ok(p) = answer::proof(m) {
                assert_eq!(p.device_key[0], 4);
            }
        }
        3 => {
            if let Ok(d) = answer::devices(m, admin) {
                assert!(d.len() <= 64);
                assert!(admin || d.len() <= 1);
                for (i, a) in d.iter().enumerate() {
                    assert!(text::is_clean(&a.name, text::NAME_MAX));
                    assert!(d[i + 1..].iter().all(|b| b.key_id != a.key_id));
                }
            }
        }
        4 => {
            let _ = answer::nonce(m);
        }
        5 => {
            if let Ok(w) = answer::watch_paired(m) {
                assert_eq!(w.host_id.len(), 16);
                assert!(text::is_clean(&w.relay_url, 2048));
            }
        }
        6 => {
            if let Ok(t) = answer::ticket(m) {
                assert_eq!(t.ticket.expose().len(), 106);
            }
        }
        7 => {
            if let Ok(k) = answer::identity(m) {
                assert_eq!(key_id(&k.public), k.key_id);
            }
        }
        8 => {
            if let Ok(i) = answer::daemon_info(m) {
                assert!(text::is_clean(&i.app_version, text::NAME_MAX));
            }
        }
        9 => {
            if let Ok(s) = answer::service_status(m) {
                assert!(text::is_clean(&s.url_redacted, 2048));
            }
        }
        10 => {
            if let Ok(g) = answer::grant_needs(m) {
                assert!(g.wanted.len() <= 3);
                assert_eq!(g.daemon_key[0], 4);
            }
        }
        11 => {
            let _ = answer::sync_status(m);
        }
        12 => {
            if let Ok(w) = answer::join_wrap(m) {
                assert!(!w.expose().is_empty() && w.expose().len() <= 256);
            }
        }
        13 => {
            if let Ok(v) = answer::managed_applied(m) {
                assert!(v.len() <= 64);
            }
        }
        // J2 additions.
        14 => {
            let expect = admin.then_some([7; 16]);
            if let Ok(p) = answer::paired_via(m, expect) {
                match p {
                    crate::PairedVia::Paired {
                        daemon_key_id,
                        daemon_name,
                        ..
                    } => {
                        assert!(expect.is_none_or(|e| e == daemon_key_id));
                        assert!(text::is_clean(&daemon_name, text::HOST_LABEL_MAX));
                    }
                    crate::PairedVia::Check { .. } => assert!(expect.is_none()),
                }
            }
        }
        15 => {
            if let Ok(r) = answer::daemon_key_rotation(m) {
                assert!(r.acked <= r.devices);
                assert_ne!(r.next_key_id, Some(r.current_key_id));
            }
        }
        16 => {
            if let Ok(c) = answer::recovery_code(m) {
                assert!(!c.expose().is_empty());
            }
        }
        // J4: `SyncInvite`'s answer.
        17 => {
            if let Ok(u) = answer::sync_invite_uri(m) {
                assert!(!u.expose().is_empty());
                assert!(u.expose().bytes().all(|b| b.is_ascii_graphic()));
            }
        }
        // After Phase 6: `KnownDaemons` (mobile spec 18.2, kinds 0xB3 and
        // 0xB4), `RotateOwnKey`, `BrokerLinkStatus`, `JoinMint`.
        19 => {
            if let Ok(d) = answer::known_daemons(m) {
                assert!(d.len() <= 256);
                for k in &d {
                    assert!(text::is_clean(&k.name, 255));
                    assert!(k.endpoints.len() <= 4);
                    assert!(k.endpoints.iter().all(|e| text::is_clean(e, 255)));
                    assert!(
                        k.broker_url
                            .as_ref()
                            .is_none_or(|u| text::is_clean(u, 2048))
                    );
                }
            }
        }
        20 => {
            if let Ok(r) = answer::own_key_rotation(m) {
                for (_, name, _) in &r.results {
                    assert!(text::is_clean(name, 255));
                }
            }
        }
        21 => {
            if let Ok(s) = answer::broker_link_status(m) {
                assert!(s.limits.iter().all(|(n, _)| text::is_clean(n, 64)));
                assert!(s.error.as_ref().is_none_or(|e| text::is_clean(e, 256)));
            }
        }
        22 => {
            if let Ok(j) = answer::join_minted(m) {
                assert_eq!(j.secret.expose().len(), 32);
                assert!(!j.wrap.expose().is_empty());
            }
        }
        _ => {
            let _ = answer::done(&m);
        }
    }
}

/// The kernel's list of bound Unix sockets, as root reads it to find
/// another account's service (`root::bound_sockets`): whatever the list
/// holds, every path returned is absolute, fits a socket address, has no
/// NUL, ends in the socket's file name and comes once, and there are at
/// most `root::PATHS_MAX`. Does nothing where the reader is not built.
pub fn proc_net_unix(data: &[u8]) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let name = crate::root::socket_file_name();
        let out = crate::root::bound_sockets(data, &name);
        assert!(out.len() <= crate::root::PATHS_MAX);
        for (i, p) in out.iter().enumerate() {
            let b = p.as_os_str().as_bytes();
            assert_eq!(b.first(), Some(&b'/'));
            assert!(b.len() <= 107);
            assert!(!b.contains(&0));
            assert!(b.ends_with(format!("/{name}").as_bytes()));
            assert!(!out[..i].contains(p));
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = data;
}

/// The `Dial` preamble against a local daemon whose bytes are `data`
/// after the first byte (which picks a TLS or a broker target): whatever
/// the bytes, the preamble ends; when it succeeds, `Dialed` named the
/// pinned key, and it read whole frames only.
pub fn dial_preamble(data: &[u8]) {
    let Some((&sel, rest)) = data.split_first() else {
        return;
    };
    let mut key = vec![4u8; 65];
    key[1] = sel;
    let target = if sel & 1 == 0 {
        DialTarget::Tls {
            addr: "127.0.0.1:1".into(),
            daemon_key: key.clone(),
        }
    } else {
        DialTarget::Broker {
            url: "https://b".into(),
            routing_id: [sel; 16],
            daemon_key: key.clone(),
            ticket: vec![sel; 106],
        }
    };
    let mut io = Script {
        input: rest,
        pos: 0,
        written: 0,
    };
    if let Ok(id) = crate::dial::preamble(&mut io, &target) {
        assert_eq!(id, key_id(&key));
        assert!(io.written > 0);
    }
}

/// A local daemon that says `input` and swallows what it is told.
struct Script<'a> {
    input: &'a [u8],
    pos: usize,
    written: usize,
}

impl Read for Script<'_> {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let n = b.len().min(self.input.len() - self.pos);
        b[..n].copy_from_slice(&self.input[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Write for Script<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        // Bounded: a preamble that answers pings forever ends at the
        // input's end anyway.
        self.written = self.written.saturating_add(b.len());
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
