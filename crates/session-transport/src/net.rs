//! Network endpoints (`docs/specs/supporter-services.md` 6.1, 6.5,
//! 27.2.1): the bind policy of the daemon's TLS listener ([`check_bind`],
//! [`classify_bind`]), the text form of a direct endpoint
//! ([`parse_endpoint`], [`format_endpoint`]; the pairing URI's `e` and
//! `DialTarget::Tls`'s `addr`), a TCP connect with a deadline for the
//! dialler ([`connect_tcp`]), and the [`NetEndpoint`] trait.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::Instant;

use crate::{ListenerStopper, Transport, TransportError};

/// A network endpoint of the daemon's listener: each `accept` returns a
/// connection whose handshake is done and whose `PeerInfo` is set (or an
/// unpaired connection, spec 5.1).
///
/// The daemon's TLS listener (`sessiond`'s `listen` module) does not
/// implement it: a TLS connection must reach the connection layer with
/// its exporter (`ConnInfo.exporter`), which a `Box<dyn Transport>` cannot
/// carry, and its handshakes run on a bounded pool rather than in
/// `accept`. Kept for the endpoint list of spec 24 (a later transport
/// whose connections need nothing beside the transport).
pub trait NetEndpoint: Send {
    /// The next connection. Blocks.
    fn accept(&mut self) -> Result<Box<dyn Transport>, TransportError>;
    /// A handle that stops `accept`.
    fn stopper(&self) -> ListenerStopper;
}

/// What kind of address a listener would bind (spec 6.1). IPv4-mapped
/// IPv6 addresses (`::ffff:a.b.c.d`) are classified by their IPv4
/// address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BindClass {
    /// `127.0.0.0/8`, `::1`.
    Loopback,
    /// RFC 1918: `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`.
    Private,
    /// RFC 6598 shared address space `100.64.0.0/10` (the range common
    /// mesh VPNs use).
    Shared,
    /// IPv6 unique local `fc00::/7`.
    UniqueLocal,
    /// IPv6 link-local `fe80::/10`.
    LinkLocal,
    /// IPv4 link-local `169.254.0.0/16`: not in 6.1's list, so it needs
    /// the opt-in like a public address (our reading of 6.1).
    LinkLocalV4,
    /// The unspecified address (`0.0.0.0`, `::`, `::ffff:0.0.0.0`): every
    /// interface.
    Wildcard,
    /// Anything else that can be bound: reachable from other networks
    /// (global unicast, and the documentation, benchmarking, 6to4, NAT64
    /// and deprecated ranges, which are treated as public).
    Public,
    /// Not a unicast address of this host (multicast, broadcast,
    /// `0.0.0.0/8` but `0.0.0.0`, `240.0.0.0/4`): refused whatever the
    /// opt-in says.
    Never,
}

impl BindClass {
    /// Whether this class may be bound without
    /// `allow_public_bind = "i-understand"`.
    #[must_use]
    pub const fn allowed_by_default(self) -> bool {
        matches!(
            self,
            Self::Loopback | Self::Private | Self::Shared | Self::UniqueLocal | Self::LinkLocal
        )
    }
}

/// Classifies `ip` for the bind policy (spec 6.1).
#[must_use]
pub fn classify_bind(ip: IpAddr) -> BindClass {
    match ip {
        IpAddr::V4(v4) => classify_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => classify_v4(v4),
            None => classify_v6(v6),
        },
    }
}

fn classify_v4(ip: Ipv4Addr) -> BindClass {
    let o = ip.octets();
    if ip.is_unspecified() {
        BindClass::Wildcard
    } else if o[0] == 127 {
        BindClass::Loopback
    } else if o[0] == 10 || (o[0] == 172 && (o[1] & 0xf0) == 16) || (o[0] == 192 && o[1] == 168) {
        BindClass::Private
    } else if o[0] == 100 && (o[1] & 0xc0) == 64 {
        BindClass::Shared
    } else if o[0] == 169 && o[1] == 254 {
        BindClass::LinkLocalV4
    } else if o[0] == 0 || o[0] >= 224 {
        // 0.0.0.0/8 ("this network"), multicast 224.0.0.0/4, reserved
        // 240.0.0.0/4 and the limited broadcast 255.255.255.255.
        BindClass::Never
    } else {
        BindClass::Public
    }
}

fn classify_v6(ip: Ipv6Addr) -> BindClass {
    let s = ip.segments();
    if ip.is_unspecified() {
        BindClass::Wildcard
    } else if ip.is_loopback() {
        BindClass::Loopback
    } else if (s[0] & 0xff00) == 0xff00 {
        BindClass::Never
    } else if (s[0] & 0xfe00) == 0xfc00 {
        BindClass::UniqueLocal
    } else if (s[0] & 0xffc0) == 0xfe80 {
        BindClass::LinkLocal
    } else {
        BindClass::Public
    }
}

/// Whether the daemon may bind `addr` (6.1): loopback, RFC 1918, RFC
/// 6598, IPv6 unique local and IPv6 link-local addresses always; wildcard,
/// public and IPv4 link-local addresses only with `allow_public` (the
/// `allow_public_bind = "i-understand"` opt-in); multicast, broadcast and
/// reserved addresses never. The port is not judged (the configuration
/// refuses port 0; tests bind `127.0.0.1:0`).
///
/// A refusal is `TransportError::Io` of kind `PermissionDenied` naming the
/// address and the reason.
pub fn check_bind(addr: SocketAddr, allow_public: bool) -> Result<(), TransportError> {
    let class = classify_bind(addr.ip());
    let why = match class {
        c if c.allowed_by_default() => return Ok(()),
        BindClass::Never => "it is not a unicast address of this host",
        _ if allow_public => return Ok(()),
        BindClass::Wildcard => {
            "it listens on every interface; set sessiond.listen.allow_public_bind = \"i-understand\" to allow it"
        }
        _ => {
            "it is not a loopback, private, shared (100.64.0.0/10), unique-local or link-local address; set sessiond.listen.allow_public_bind = \"i-understand\" to allow it"
        }
    };
    Err(TransportError::Io(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("refusing to listen on {addr}: {why}"),
    )))
}

/// The longest endpoint text accepted (`DialTarget::Tls`'s cap, spec 6.4).
pub const MAX_ENDPOINT_BYTES: usize = 255;

/// Parses a direct endpoint, `ip:port` or `[ipv6]:port` (spec 7.2's `e`,
/// 6.4's `DialTarget::Tls`): an IP literal (no host name, so nothing is
/// resolved), a port from 1 to 65535, at most [`MAX_ENDPOINT_BYTES`]. An
/// IPv6 zone (`%…`) is refused: it names an interface of the sender, not
/// of the receiver.
pub fn parse_endpoint(s: &str) -> Result<SocketAddr, &'static str> {
    if s.is_empty() || s.len() > MAX_ENDPOINT_BYTES {
        return Err("an endpoint is 1 to 255 bytes");
    }
    if s.contains('%') {
        return Err("an endpoint has no IPv6 zone");
    }
    let a: SocketAddr = s
        .parse()
        .map_err(|_| "an endpoint is an IP address and a port, like 192.168.1.5:7443 or [fd00::5]:7443")?;
    if a.port() == 0 {
        return Err("an endpoint needs a port from 1 to 65535");
    }
    Ok(a)
}

/// The text form [`parse_endpoint`] reads: `ip:port`, `[ipv6]:port`
/// (without a zone).
#[must_use]
pub fn format_endpoint(a: SocketAddr) -> String {
    match a {
        SocketAddr::V4(v4) => format!("{}:{}", v4.ip(), v4.port()),
        SocketAddr::V6(v6) => format!("[{}]:{}", v6.ip(), v6.port()),
    }
}

/// Connects to `addr` before `deadline` with `TCP_NODELAY` set (the
/// dialler's first step, spec 6.5). A passed deadline is `TimedOut`.
pub fn connect_tcp(addr: SocketAddr, deadline: Instant) -> io::Result<TcpStream> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the connect deadline passed",
        ));
    }
    let s = TcpStream::connect_timeout(&addr, left)?;
    s.set_nodelay(true)?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn the_bind_classes_of_a_table_of_addresses() {
        use BindClass as B;
        let table: &[(&str, BindClass)] = &[
            ("127.0.0.1", B::Loopback),
            ("127.255.0.9", B::Loopback),
            ("::1", B::Loopback),
            ("::ffff:127.0.0.1", B::Loopback),
            ("10.0.0.1", B::Private),
            ("10.255.255.254", B::Private),
            ("172.16.0.1", B::Private),
            ("172.31.255.1", B::Private),
            ("172.15.0.1", B::Public),
            ("172.32.0.1", B::Public),
            ("192.168.1.5", B::Private),
            ("192.169.1.5", B::Public),
            ("::ffff:192.168.1.5", B::Private),
            ("::ffff:10.1.2.3", B::Private),
            ("100.64.0.1", B::Shared),
            ("100.127.255.254", B::Shared),
            ("100.63.255.255", B::Public),
            ("100.128.0.1", B::Public),
            ("fd00::5", B::UniqueLocal),
            ("fc00::1", B::UniqueLocal),
            ("fe80::1", B::LinkLocal),
            ("febf::1", B::LinkLocal),
            ("fec0::1", B::Public),
            ("169.254.1.1", B::LinkLocalV4),
            ("::ffff:169.254.1.1", B::LinkLocalV4),
            ("0.0.0.0", B::Wildcard),
            ("::", B::Wildcard),
            ("::ffff:0.0.0.0", B::Wildcard),
            ("8.8.8.8", B::Public),
            ("1.1.1.1", B::Public),
            ("::ffff:8.8.8.8", B::Public),
            ("2001:db8::1", B::Public),
            ("2606:4700::1111", B::Public),
            ("64:ff9b::808:808", B::Public),
            ("2002:c0a8:105::1", B::Public),
            ("::808:808", B::Public),
            ("192.0.2.1", B::Public),
            ("224.0.0.1", B::Never),
            ("239.1.1.1", B::Never),
            ("240.0.0.1", B::Never),
            ("255.255.255.255", B::Never),
            ("0.1.2.3", B::Never),
            ("::ffff:224.0.0.1", B::Never),
            ("ff02::1", B::Never),
            ("ff05::2", B::Never),
        ];
        for (a, want) in table {
            assert_eq!(classify_bind(ip(a)), *want, "{a}");
        }
    }

    #[test]
    fn check_bind_follows_the_classes_and_the_opt_in() {
        let ok_always = [
            "127.0.0.1:7443",
            "[::1]:7443",
            "10.1.2.3:7443",
            "172.20.0.1:7443",
            "192.168.1.5:7443",
            "100.100.1.1:7443",
            "[fd12:3456::1]:7443",
            "[fe80::1]:7443",
            "[::ffff:192.168.0.2]:7443",
            "127.0.0.1:0",
        ];
        for a in ok_always {
            let a: SocketAddr = a.parse().unwrap();
            assert!(check_bind(a, false).is_ok(), "{a}");
            assert!(check_bind(a, true).is_ok(), "{a}");
        }
        let opt_in = [
            "0.0.0.0:7443",
            "[::]:7443",
            "[::ffff:0.0.0.0]:7443",
            "8.8.8.8:7443",
            "[2001:db8::1]:7443",
            "[::ffff:8.8.8.8]:7443",
            "169.254.3.4:7443",
            "[fec0::1]:7443",
        ];
        for a in opt_in {
            let a: SocketAddr = a.parse().unwrap();
            let e = check_bind(a, false).unwrap_err();
            match e {
                TransportError::Io(io) => {
                    assert_eq!(io.kind(), io::ErrorKind::PermissionDenied, "{a}");
                    assert!(io.to_string().contains("allow_public_bind"), "{a}: {io}");
                }
                other => panic!("{a}: {other:?}"),
            }
            assert!(check_bind(a, true).is_ok(), "{a}");
        }
        let never = [
            "224.0.0.1:7443",
            "255.255.255.255:7443",
            "[ff02::1]:7443",
            "0.0.0.1:7443",
            "[::ffff:239.0.0.1]:7443",
        ];
        for a in never {
            let a: SocketAddr = a.parse().unwrap();
            assert!(check_bind(a, false).is_err(), "{a}");
            assert!(check_bind(a, true).is_err(), "{a}");
        }
    }

    #[test]
    fn endpoints_parse_strictly_and_round_trip() {
        for s in [
            "192.168.1.5:7443",
            "[fd00::5]:7443",
            "127.0.0.1:1",
            "[::1]:65535",
        ] {
            let a = parse_endpoint(s).unwrap();
            assert_eq!(format_endpoint(a), s);
        }
        for bad in [
            "",
            "host:7443",
            "192.168.1.5",
            "192.168.1.5:0",
            "192.168.1.5:65536",
            "fd00::5:7443",
            "[fe80::1%eth0]:7443",
            "[fe80::1%2]:7443",
            " 192.168.1.5:7443",
            "192.168.1.5:7443 ",
            "[::1]:",
        ] {
            assert!(parse_endpoint(bad).is_err(), "{bad:?}");
        }
        assert!(parse_endpoint(&"1".repeat(256)).is_err());
    }

    #[test]
    fn connect_tcp_honours_a_passed_deadline() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        let e = connect_tcp(a, Instant::now()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        let s = connect_tcp(a, Instant::now() + std::time::Duration::from_secs(5)).unwrap();
        assert!(s.nodelay().unwrap());
    }
}
