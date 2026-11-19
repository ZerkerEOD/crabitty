//! The RPC side: the host calls `guest.activate`, `guest.deactivate`,
//! `notify-channel.validate` and `notify-channel.deliver`; a delivery asks
//! the host for a socket (`net-connect.connect`) and submits the message
//! over it.

use std::net::TcpStream;

use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::remote::{
    Delivered, Delivery, DeliveryError, NetConnectResult, NotifyDeliverArgs, NotifyDeliverResult,
    NotifyValidateArgs, NotifyValidateResult, names,
};
use crabitty_plugin_rpc::value::Value;

use crate::message;
use crate::options::Config;
use crate::smtp::{self, Failure, TlsConnect};

/// Opens the connection to the SMTP server: the host's broker in the
/// plugin, a plain connect to a loopback server in tests.
pub trait Connector {
    /// A socket connected to `host:port`.
    fn connect(&mut self, host: &str, port: u16) -> Result<TcpStream, Failure>;
}

/// `notify-channel.validate`.
pub fn validate(kind: &str, options_json: &str) -> Result<(), String> {
    if kind != crate::KIND {
        let k: String = kind.chars().filter(|c| !c.is_control()).take(40).collect();
        return Err(format!("this plugin provides no channel kind {k:?}"));
    }
    Config::parse(options_json).map(drop)
}

/// `notify-channel.deliver`: composes and submits. Messages never contain
/// the secret.
pub fn deliver(
    d: &Delivery,
    now_s: u64,
    connector: &mut dyn Connector,
    tls: &dyn TlsConnect,
) -> Result<Delivered, DeliveryError> {
    let fail = |f: Failure| {
        let mut message = f.message;
        if let Some(s) = d.secret.as_deref().filter(|s| !s.is_empty()) {
            message = message.replace(s, "<redacted>");
        }
        message.truncate(message.floor_char_boundary(1024));
        DeliveryError {
            retryable: f.retryable,
            message,
        }
    };
    if d.kind != crate::KIND {
        return Err(fail(Failure::fatal("not an e-mail channel")));
    }
    let c = Config::parse(&d.options_json).map_err(|e| fail(Failure::fatal(e)))?;
    if c.username.is_some() && d.secret.as_deref().is_none_or(str::is_empty) {
        return Err(fail(Failure::fatal(
            "the channel names a user but has no secret (the password): notify secret set",
        )));
    }
    let msg = message::compose(&c, &d.event_id, &d.channel, &d.text, now_s);
    let tcp = connector.connect(&c.host, c.port).map_err(fail)?;
    let receipt = smtp::submit(tcp, &c, d.secret.as_deref(), &msg, tls).map_err(fail)?;
    let receipt: String = receipt.chars().take(200).collect();
    Ok(Delivered {
        receipt: (!receipt.is_empty()).then_some(receipt),
    })
}

/// Calls the host (the plugin's RPC connection, or a fake in tests).
pub trait Host {
    /// Calls `name`: the returned bytes and the descriptor that came with
    /// them, or why the call failed.
    fn call(
        &mut self,
        name: &str,
        args: &[u8],
    ) -> Result<(Vec<u8>, Option<crabitty_plugin_rpc::conn::OsHandle>), String>;
}

impl Host for crabitty_plugin_rpc::client::PluginConn {
    fn call(
        &mut self,
        name: &str,
        args: &[u8],
    ) -> Result<(Vec<u8>, Option<crabitty_plugin_rpc::conn::OsHandle>), String> {
        match crabitty_plugin_rpc::client::PluginConn::call(self, name, args) {
            Ok((Response::Returned(b), h)) => Ok((b, h)),
            Ok((Response::Failed(m), _)) => Err(m),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// [`Connector`] over the host's `net-connect.connect`.
pub struct BrokerConnector<'a, H: Host>(pub &'a mut H);

impl<H: Host> Connector for BrokerConnector<'_, H> {
    fn connect(&mut self, host: &str, port: u16) -> Result<TcpStream, Failure> {
        let args = (host.to_owned(), port).to_bytes();
        let (bytes, handle) = self
            .0
            .call(names::NET_CONNECT, &args)
            .map_err(|e| Failure::retry(format!("the host could not connect: {e}")))?;
        match NetConnectResult::from_bytes(&bytes) {
            Ok(Ok(_)) => socket(handle),
            Ok(Err(e)) => {
                use crabitty_plugin_rpc::api::WitError as W;
                let retryable = !matches!(e, W::Denied(_) | W::Invalid(_) | W::Unsupported(_));
                Err(Failure {
                    retryable,
                    message: format!("connecting to {host}:{port}: {e}"),
                })
            }
            Err(_) => Err(Failure::fatal("the host's answer did not decode")),
        }
    }
}

#[cfg(unix)]
fn socket(handle: Option<crabitty_plugin_rpc::conn::OsHandle>) -> Result<TcpStream, Failure> {
    handle
        .map(TcpStream::from)
        .ok_or_else(|| Failure::fatal("the host sent no socket"))
}

#[cfg(not(unix))]
fn socket(_: Option<crabitty_plugin_rpc::conn::OsHandle>) -> Result<TcpStream, Failure> {
    Err(Failure::fatal(
        "e-mail channels need brokered sockets, which this platform does not have yet",
    ))
}

/// The service's TLS configuration.
#[cfg(unix)]
fn tls() -> Result<crate::tls::RustlsConnect, Failure> {
    crate::tls::RustlsConnect::mozilla().map_err(Failure::fatal)
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Answers one host call.
pub fn handle<H: Host>(host: &mut H, name: &str, args: &[u8]) -> Response {
    match name {
        "guest.activate" => Response::Returned(Ok::<(), String>(()).to_bytes()),
        "guest.deactivate" => Response::Returned(Vec::new()),
        names::NOTIFY_VALIDATE => match NotifyValidateArgs::from_bytes(args) {
            Ok((kind, options)) => {
                let r: NotifyValidateResult = validate(&kind, &options);
                Response::Returned(r.to_bytes())
            }
            Err(e) => Response::Failed(e.to_string()),
        },
        names::NOTIFY_DELIVER => match NotifyDeliverArgs::from_bytes(args) {
            Ok((d,)) => {
                let r: NotifyDeliverResult = deliver_with_host(host, &d);
                Response::Returned(r.to_bytes())
            }
            Err(e) => Response::Failed(e.to_string()),
        },
        other => {
            let n: String = other.chars().filter(|c| !c.is_control()).take(64).collect();
            Response::Failed(format!("unknown function {n}"))
        }
    }
}

#[cfg(unix)]
fn deliver_with_host<H: Host>(host: &mut H, d: &Delivery) -> NotifyDeliverResult {
    let tls = tls().map_err(|f| DeliveryError {
        retryable: false,
        message: f.message,
    })?;
    deliver(d, now_s(), &mut BrokerConnector(host), &tls)
}

#[cfg(not(unix))]
fn deliver_with_host<H: Host>(_host: &mut H, _d: &Delivery) -> NotifyDeliverResult {
    let _ = now_s;
    Err(DeliveryError {
        retryable: false,
        message: "e-mail channels need brokered sockets, which this platform does not have yet"
            .into(),
    })
}

#[cfg(test)]
mod tests;
