//! E-mail delivery against a local SMTP server on 127.0.0.1 with STARTTLS
//! and implicit TLS, using a throwaway CA and server certificate made in
//! the test (rcgen). The server is written from RFC 5321, RFC 3207 and
//! RFC 4954 (the replies those documents give); it records what the
//! client sent in plain text and over TLS. Nothing leaves the machine.
//!
//! The client trusts the throwaway CA only through
//! `RustlsConnect::with_root`, which exists only in this test build.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use hermitty_plugin_rpc::api::WitError;
use hermitty_plugin_rpc::call::Response;
use hermitty_plugin_rpc::conn::OsHandle;
use hermitty_plugin_rpc::remote::{Delivery, NotifyDeliverResult, NotifyValidateResult, names};
use hermitty_plugin_rpc::value::Value;
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair as _};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use super::*;
use crate::b64;
use crate::tls::RustlsConnect;

const USER: &str = "alerts@example.org";
const PASS: &str = "s3cret-Pa55-word";
const EVENT: &str = "01JD3K7Q8W2N5X0V6B9C4M1R7T";

/// A CA and a server certificate for `localhost` signed by it.
struct Pki {
    ca_der: Vec<u8>,
    server: Arc<ServerConfig>,
}

/// A P-256 key for rcgen, made and used with ring.
struct P256 {
    pkcs8: Vec<u8>,
    pair: EcdsaKeyPair,
}

impl P256 {
    fn generate() -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .unwrap()
            .as_ref()
            .to_vec();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8, &rng).unwrap();
        Self { pkcs8, pair }
    }
}

impl rcgen::PublicKeyData for P256 {
    fn der_bytes(&self) -> &[u8] {
        self.pair.public_key().as_ref()
    }
    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl rcgen::SigningKey for P256 {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        self.pair
            .sign(&SystemRandom::new(), msg)
            .map(|s| s.as_ref().to_vec())
            .map_err(|_| rcgen::Error::RemoteKeyError)
    }
}

fn pki() -> Pki {
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.serial_number = Some(rcgen::SerialNumber::from(1u64));
    let ca = CertifiedIssuer::self_signed(ca_params, P256::generate()).unwrap();
    let leaf_key = P256::generate();
    let mut leaf_params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    leaf_params.serial_number = Some(rcgen::SerialNumber::from(2u64));
    let leaf = leaf_params.signed_by(&leaf_key, &ca).unwrap();
    let server =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone(), ca.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.pkcs8.clone())),
            )
            .unwrap();
    Pki {
        ca_der: ca.der().to_vec(),
        server: Arc::new(server),
    }
}

#[derive(Clone)]
struct Opts {
    implicit: bool,
    starttls: bool,
    inject: bool,
    rcpt_code: u16,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            implicit: false,
            starttls: true,
            inject: false,
            rcpt_code: 250,
        }
    }
}

#[derive(Debug, Default)]
struct Log {
    plain: Vec<String>,
    tls: Vec<String>,
    authed: bool,
    rcpts: Vec<String>,
    data: Option<Vec<u8>>,
}

fn read_line(s: &mut dyn Read) -> Option<String> {
    let mut line = Vec::new();
    let mut b = [0u8];
    loop {
        match s.read(&mut b) {
            Ok(1) => {
                line.push(b[0]);
                if line.ends_with(b"\r\n") {
                    line.truncate(line.len() - 2);
                    return Some(String::from_utf8_lossy(&line).into_owned());
                }
            }
            _ => return None,
        }
    }
}

enum Next {
    StartTls,
    Done,
}

/// One phase of the session (plain or TLS).
fn serve<S: Read + Write>(s: &mut S, o: &Opts, log: &Mutex<Log>, in_tls: bool) -> Next {
    let say = |s: &mut S, t: &str| {
        let _ = s.write_all(t.as_bytes());
        let _ = s.flush();
    };
    if !in_tls || o.implicit {
        say(s, "220 fake.example ESMTP ready\r\n");
    }
    while let Some(line) = read_line(s) {
        {
            let mut l = log.lock().unwrap();
            if in_tls { &mut l.tls } else { &mut l.plain }.push(line.clone());
        }
        let upper = line.to_ascii_uppercase();
        let verb = upper.split(' ').next().unwrap_or("");
        match verb {
            "EHLO" if in_tls => say(
                s,
                "250-fake.example\r\n250-AUTH LOGIN PLAIN\r\n250 SIZE 10240000\r\n",
            ),
            "EHLO" if o.starttls => {
                say(s, "250-fake.example\r\n250-PIPELINING\r\n250 STARTTLS\r\n")
            }
            "EHLO" => say(s, "250-fake.example\r\n250 8BITMIME\r\n"),
            "STARTTLS" if !in_tls && o.starttls => {
                if o.inject {
                    say(s, "220 2.0.0 Ready to start TLS\r\n250 injected\r\n");
                } else {
                    say(s, "220 2.0.0 Ready to start TLS\r\n");
                }
                return Next::StartTls;
            }
            _ if !in_tls && verb != "QUIT" => {
                say(s, "530 5.7.0 Must issue a STARTTLS command first\r\n")
            }
            "AUTH" => {
                let resp = line.split(' ').nth(2).unwrap_or("");
                let want = format!("\0{USER}\0{PASS}");
                if b64::decode(resp).as_deref() == Some(want.as_bytes()) {
                    log.lock().unwrap().authed = true;
                    say(s, "235 2.7.0 Authentication successful\r\n");
                } else {
                    say(s, "535 5.7.8 Authentication credentials invalid\r\n");
                }
            }
            "MAIL" if !log.lock().unwrap().authed => {
                say(s, "530 5.7.0 Authentication required\r\n")
            }
            "MAIL" => say(s, "250 2.1.0 Ok\r\n"),
            "RCPT" => {
                log.lock().unwrap().rcpts.push(line[8..].to_owned());
                match o.rcpt_code {
                    250 => say(s, "250 2.1.5 Ok\r\n"),
                    451 => say(s, "451 4.3.0 Mail server temporarily rejected message\r\n"),
                    _ => say(s, "550 5.1.1 Recipient address rejected: User unknown\r\n"),
                }
            }
            "DATA" => {
                say(s, "354 End data with <CR><LF>.<CR><LF>\r\n");
                let mut data = Vec::new();
                loop {
                    let Some(l) = read_line(s) else {
                        return Next::Done;
                    };
                    if l == "." {
                        break;
                    }
                    let l = l.strip_prefix('.').unwrap_or(&l);
                    data.extend_from_slice(l.as_bytes());
                    data.extend_from_slice(b"\r\n");
                }
                log.lock().unwrap().data = Some(data);
                say(s, "250 2.0.0 Ok: queued as FAKE123\r\n");
            }
            "QUIT" => {
                say(s, "221 2.0.0 Bye\r\n");
                return Next::Done;
            }
            _ => say(s, "502 5.5.2 Error: command not recognized\r\n"),
        }
    }
    Next::Done
}

fn server(pki: &Pki, o: Opts) -> (SocketAddr, Arc<Mutex<Log>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let log = Arc::new(Mutex::new(Log::default()));
    let (lg, cfg) = (log.clone(), pki.server.clone());
    thread::spawn(move || {
        let Ok((tcp, _)) = l.accept() else { return };
        tcp.set_read_timeout(Some(Duration::from_secs(10))).ok();
        let tls_phase = |tcp: TcpStream| {
            let conn = ServerConnection::new(cfg.clone()).unwrap();
            let mut s = StreamOwned::new(conn, tcp);
            serve(&mut s, &o, &lg, true);
        };
        if o.implicit {
            tls_phase(tcp);
            return;
        }
        let mut tcp = tcp;
        if let Next::StartTls = serve(&mut tcp, &o, &lg, false) {
            tls_phase(tcp);
        }
    });
    (addr, log)
}

struct Direct(SocketAddr);

impl Connector for Direct {
    fn connect(&mut self, host: &str, _port: u16) -> Result<TcpStream, Failure> {
        assert_eq!(host, "localhost");
        TcpStream::connect(self.0).map_err(|e| Failure::retry(e.to_string()))
    }
}

fn delivery(options: serde_json::Value, secret: Option<&str>) -> Delivery {
    Delivery {
        event_id: EVENT.into(),
        channel: "mail".into(),
        kind: "email".into(),
        options_json: options.to_string(),
        secret: secret.map(str::to_owned),
        text: "command.finished · deploy/make · prod1\nexit_code: 2\n<b>see</b> https://evil.example\n.\nQUIT".into(),
        envelope_json: "{}".into(),
        attempt: 1,
    }
}

fn opts(tls: &str, port: u16) -> serde_json::Value {
    serde_json::json!({
        "host": "localhost", "port": port, "tls": tls,
        "from": USER, "to": ["ops@example.org", "oncall@example.net"], "username": USER,
    })
}

#[test]
fn starttls_then_auth_then_the_message() {
    let p = pki();
    let (addr, log) = server(&p, Opts::default());
    let tls = RustlsConnect::with_root(&p.ca_der);
    let ok = deliver(
        &delivery(opts("starttls", addr.port()), Some(PASS)),
        0,
        &mut Direct(addr),
        &tls,
    )
    .unwrap();
    assert_eq!(ok.receipt.as_deref(), Some("2.0.0 Ok: queued as FAKE123"));
    thread::sleep(Duration::from_millis(50));
    let l = log.lock().unwrap();
    // Nothing but EHLO and STARTTLS in plain text: no credentials.
    assert_eq!(l.plain, ["EHLO localhost", "STARTTLS"]);
    assert!(l.tls[0].starts_with("EHLO") && l.tls[1].starts_with("AUTH PLAIN "));
    assert!(l.authed);
    assert_eq!(l.rcpts, ["<ops@example.org>", "<oncall@example.net>"]);
    let data = String::from_utf8(l.data.clone().unwrap()).unwrap();
    assert!(
        data.starts_with("Date: Thu, 01 Jan 1970 00:00:00 +0000\r\nFrom: <alerts@example.org>\r\n")
    );
    assert!(data.contains("To: <ops@example.org>,\r\n <oncall@example.net>\r\n"));
    assert!(!data.contains("https://evil") && !data.contains("<b>"));
    assert!(data.ends_with("--\r\n"));
    assert!(l.tls.last().unwrap() == "QUIT");
}

#[test]
fn implicit_tls() {
    let p = pki();
    let (addr, log) = server(
        &p,
        Opts {
            implicit: true,
            ..Opts::default()
        },
    );
    let tls = RustlsConnect::with_root(&p.ca_der);
    deliver(
        &delivery(opts("implicit", addr.port()), Some(PASS)),
        0,
        &mut Direct(addr),
        &tls,
    )
    .unwrap();
    thread::sleep(Duration::from_millis(50));
    let l = log.lock().unwrap();
    assert!(l.plain.is_empty() && l.authed && l.data.is_some());
}

#[test]
fn no_starttls_means_nothing_is_sent() {
    let p = pki();
    let (addr, log) = server(
        &p,
        Opts {
            starttls: false,
            ..Opts::default()
        },
    );
    let tls = RustlsConnect::with_root(&p.ca_der);
    let e = deliver(
        &delivery(opts("starttls", addr.port()), Some(PASS)),
        0,
        &mut Direct(addr),
        &tls,
    )
    .unwrap_err();
    assert!(!e.retryable && e.message.contains("STARTTLS"), "{e:?}");
    thread::sleep(Duration::from_millis(50));
    assert_eq!(log.lock().unwrap().plain, ["EHLO localhost"]);
}

#[test]
fn data_injected_before_the_handshake_is_refused() {
    let p = pki();
    let (addr, log) = server(
        &p,
        Opts {
            inject: true,
            ..Opts::default()
        },
    );
    let tls = RustlsConnect::with_root(&p.ca_der);
    let e = deliver(
        &delivery(opts("starttls", addr.port()), Some(PASS)),
        0,
        &mut Direct(addr),
        &tls,
    )
    .unwrap_err();
    assert!(
        !e.retryable && e.message.contains("before the TLS handshake"),
        "{e:?}"
    );
    assert!(log.lock().unwrap().tls.is_empty());
}

#[test]
fn an_untrusted_certificate_is_refused_before_any_credential() {
    let p = pki();
    let other = pki();
    let (addr, log) = server(&p, Opts::default());
    let tls = RustlsConnect::with_root(&other.ca_der);
    let e = deliver(
        &delivery(opts("starttls", addr.port()), Some(PASS)),
        0,
        &mut Direct(addr),
        &tls,
    )
    .unwrap_err();
    assert!(!e.retryable && e.message.contains("certificate"), "{e:?}");
    thread::sleep(Duration::from_millis(50));
    let l = log.lock().unwrap();
    assert!(l.tls.is_empty() && !l.authed);
    // The shipped roots do not trust the throwaway CA either.
    let (addr, _) = server(&p, Opts::default());
    let e = deliver(
        &delivery(opts("starttls", addr.port()), Some(PASS)),
        0,
        &mut Direct(addr),
        &RustlsConnect::mozilla().unwrap(),
    )
    .unwrap_err();
    assert!(!e.retryable && e.message.contains("certificate"), "{e:?}");
}

#[test]
fn a_wrong_password_fails_without_showing_it() {
    let p = pki();
    let (addr, _) = server(&p, Opts::default());
    let tls = RustlsConnect::with_root(&p.ca_der);
    let wrong = "wrong-Pa55-word-123";
    let e = deliver(
        &delivery(opts("starttls", addr.port()), Some(wrong)),
        0,
        &mut Direct(addr),
        &tls,
    )
    .unwrap_err();
    assert!(!e.retryable && e.message.contains("535"), "{e:?}");
    assert!(!e.message.contains(wrong));
    let e = deliver(
        &delivery(opts("starttls", addr.port()), None),
        0,
        &mut Direct(addr),
        &tls,
    )
    .unwrap_err();
    assert!(!e.retryable && e.message.contains("secret"), "{e:?}");
}

#[test]
fn temporary_and_permanent_recipient_failures() {
    let p = pki();
    let tls = RustlsConnect::with_root(&p.ca_der);
    for (code, retryable) in [(451, true), (550, false)] {
        let (addr, _) = server(
            &p,
            Opts {
                rcpt_code: code,
                ..Opts::default()
            },
        );
        let e = deliver(
            &delivery(opts("starttls", addr.port()), Some(PASS)),
            0,
            &mut Direct(addr),
            &tls,
        )
        .unwrap_err();
        assert_eq!(e.retryable, retryable, "{e:?}");
        assert!(e.message.contains(&code.to_string()));
    }
}

/// The host side of `net-connect.connect`: a socket passed as the reply's
/// descriptor, or the broker's refusal.
struct FakeHost {
    addr: Option<SocketAddr>,
    asked: Vec<(String, u16)>,
}

impl Host for FakeHost {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<(Vec<u8>, Option<OsHandle>), String> {
        assert_eq!(name, names::NET_CONNECT);
        let (host, port) = <(String, u16)>::from_bytes(args).unwrap();
        self.asked.push((host, port));
        match self.addr {
            Some(a) => {
                let tcp = TcpStream::connect(a).unwrap();
                Ok((Ok::<u32, WitError>(7).to_bytes(), Some(OsHandle::from(tcp))))
            }
            None => Ok((
                Err::<u32, WitError>(WitError::Denied("net.connect:localhost:25".into()))
                    .to_bytes(),
                None,
            )),
        }
    }
}

#[test]
fn the_rpc_side_validates_and_uses_the_brokers_socket() {
    let mut h = FakeHost {
        addr: None,
        asked: Vec::new(),
    };
    let v = handle(
        &mut h,
        names::NOTIFY_VALIDATE,
        &("email".to_owned(), r#"{"host":"h"}"#.to_owned()).to_bytes(),
    );
    let Response::Returned(b) = v else { panic!() };
    assert!(NotifyValidateResult::from_bytes(&b).unwrap().is_err());
    let v = handle(
        &mut h,
        names::NOTIFY_VALIDATE,
        &("ntfy".to_owned(), "{}".to_owned()).to_bytes(),
    );
    let Response::Returned(b) = v else { panic!() };
    assert!(NotifyValidateResult::from_bytes(&b).unwrap().is_err());

    // The broker refuses: not retried, nothing sent.
    let d = delivery(opts("starttls", 25), Some(PASS));
    let r = handle(&mut h, names::NOTIFY_DELIVER, &(d.clone(),).to_bytes());
    let Response::Returned(b) = r else { panic!() };
    let e = NotifyDeliverResult::from_bytes(&b).unwrap().unwrap_err();
    assert!(!e.retryable && e.message.contains("denied"), "{e:?}");
    assert_eq!(h.asked, [("localhost".to_owned(), 25)]);

    // The broker connects: the service reaches the SMTP server through the
    // passed descriptor (the shipped roots refuse the test CA, so the
    // delivery stops at the certificate, after STARTTLS).
    let p = pki();
    let (addr, log) = server(&p, Opts::default());
    h.addr = Some(addr);
    let r = handle(&mut h, names::NOTIFY_DELIVER, &(d,).to_bytes());
    let Response::Returned(b) = r else { panic!() };
    let e = NotifyDeliverResult::from_bytes(&b).unwrap().unwrap_err();
    assert!(e.message.contains("certificate"), "{e:?}");
    thread::sleep(Duration::from_millis(50));
    assert_eq!(log.lock().unwrap().plain, ["EHLO localhost", "STARTTLS"]);

    let Response::Failed(_) = handle(&mut h, "guest.on-timer", &[]) else {
        panic!()
    };
    let Response::Returned(_) = handle(&mut h, "guest.activate", &[]) else {
        panic!()
    };
}
