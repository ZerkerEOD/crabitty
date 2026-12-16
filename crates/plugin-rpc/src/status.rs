//! Rust shapes of the API 1.7 types the service RPC carries (the worlds
//! `plugin-ext7` and `service-ext7`: interface `ui2` of
//! `crates/plugin-api/wit/ui2.wit`). Field and case order follow the WIT
//! exactly; the encoding is [`crate::value`]; `WIRE.md` 5.10 lists the
//! function.
//!
//! An icon travels as its case index; an index past the last case does not
//! decode, so the host refuses an icon it does not know instead of
//! guessing one. Nothing here changes the frames, the control channel or
//! [`crate::PROTOCOL_VERSION`]: a new function is a new name (WIRE.md 8).

use crate::api::WitError;
use crate::call::Response;
use crate::client::PluginConn;
use crate::value::{Reader, Value, ValueError, Writer};

/// Function names of API 1.7 (`<interface>.<function>`, as in the WIT).
pub mod names {
    /// `ui2.set-status-icon` (plugin → host).
    pub const SET_STATUS_ICON: &str = "ui2.set-status-icon";

    /// The API 1.7 functions a service may call (WIRE.md 5.10), in WIT
    /// order.
    pub const HOST: &[&str] = &[SET_STATUS_ICON];
}

/// Most characters of the short text beside an icon; the host cuts a
/// longer one.
pub const MAX_SHORT_CHARS: usize = 12;

/// `ui2.status-icon`: the icons a plugin may name for a status item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatusIcon {
    /// `check`.
    Check,
    /// `cross`.
    Cross,
    /// `robot`.
    Robot,
    /// `shield`.
    Shield,
    /// `record`.
    Record,
    /// `plug`.
    Plug,
    /// `people`.
    People,
    /// `lock`.
    Lock,
    /// `alert`.
    Alert,
    /// `bell`.
    Bell,
    /// `search`.
    Search,
}

impl StatusIcon {
    /// Every case, in WIT order (the index is the case's encoding).
    pub const ALL: [Self; 11] = [
        Self::Check,
        Self::Cross,
        Self::Robot,
        Self::Shield,
        Self::Record,
        Self::Plug,
        Self::People,
        Self::Lock,
        Self::Alert,
        Self::Bell,
        Self::Search,
    ];

    /// The WIT name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Cross => "cross",
            Self::Robot => "robot",
            Self::Shield => "shield",
            Self::Record => "record",
            Self::Plug => "plug",
            Self::People => "people",
            Self::Lock => "lock",
            Self::Alert => "alert",
            Self::Bell => "bell",
            Self::Search => "search",
        }
    }

    /// The case named `name` exactly (WIT spelling); `None` for any other
    /// text.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|i| i.as_str() == name)
    }

    fn index(self) -> u64 {
        Self::ALL.iter().position(|i| *i == self).unwrap_or(0) as u64
    }
}

impl Value for StatusIcon {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(self.index());
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        let i = r.case(Self::ALL.len() as u32)? as usize;
        Ok(Self::ALL[i])
    }
}

/// Arguments of `ui2.set-status-icon`: item, window, icon, short text.
pub type SetStatusIconArgs = (String, Option<u64>, Option<StatusIcon>, Option<String>);
/// Result of `ui2.set-status-icon`.
pub type SetStatusIconResult = Result<(), WitError>;

/// Whether `e`, from [`PluginConn::set_status_icon`], says the host does
/// not have the function (a host older than API 1.7). A service goes on
/// with its words alone then.
pub fn is_unknown_function(e: &WitError) -> bool {
    matches!(e, WitError::Other(m) if m.contains("unknown function"))
}

impl PluginConn {
    /// `ui2.set-status-icon`: the icon and the short text (at most
    /// [`MAX_SHORT_CHARS`] characters) of the status item `item` the
    /// manifest declares, in `window` or every window; `icon` `None` takes
    /// the icon away again. Capability: `ui.status`.
    ///
    /// # Errors
    /// The host's answer (`denied`, `invalid` for an undeclared item,
    /// `unsupported` in the session daemon), or [`WitError::Other`] when
    /// the call could not be made; on a host older than API 1.7 that one
    /// says "unknown function" ([`is_unknown_function`]).
    pub fn set_status_icon(
        &mut self,
        item: &str,
        window: Option<u64>,
        icon: Option<StatusIcon>,
        short: Option<&str>,
    ) -> Result<(), WitError> {
        let args: SetStatusIconArgs = (item.to_owned(), window, icon, short.map(str::to_owned));
        let reply = self
            .call(names::SET_STATUS_ICON, &args.to_bytes())
            .map(|(r, _)| r)
            .map_err(|e| e.to_string());
        unit_result(names::SET_STATUS_ICON, reply)
    }
}

/// A unit call's result from its response: the channel's or the host's
/// failure to run it, and an answer that does not decode, become
/// [`WitError::Other`] naming the function.
fn unit_result(name: &str, reply: Result<Response, String>) -> Result<(), WitError> {
    match reply {
        Ok(Response::Returned(b)) => match SetStatusIconResult::from_bytes(&b) {
            Ok(r) => r,
            Err(e) => Err(WitError::Other(format!("{name}: {e}"))),
        },
        Ok(Response::Failed(m)) => Err(WitError::Other(format!("{name}: {m}"))),
        Err(m) => Err(WitError::Other(format!("{name}: {m}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt<T: Value + PartialEq + std::fmt::Debug>(v: T) {
        assert_eq!(T::from_bytes(&v.to_bytes()), Ok(v));
    }

    /// Broken, an icon would travel under another case index than the
    /// WIT's, an index past the list would be read as some icon, or the
    /// arguments would be laid out out of the WIT's order.
    #[test]
    fn icons_round_trip_and_unknown_ones_are_refused() {
        for (i, icon) in StatusIcon::ALL.into_iter().enumerate() {
            assert_eq!(icon.to_bytes(), vec![i as u8], "{icon:?}");
            rt(icon);
            assert_eq!(StatusIcon::parse(icon.as_str()), Some(icon));
        }
        assert_eq!(StatusIcon::ALL.len(), 11);
        assert!(StatusIcon::from_bytes(&[11]).is_err());
        assert!(StatusIcon::from_bytes(&[0xff, 0x01]).is_err());
        assert_eq!(StatusIcon::parse("Robot"), None);
        assert_eq!(StatusIcon::parse("robot "), None);
        assert_eq!(StatusIcon::parse(""), None);
        let a: SetStatusIconArgs = (
            "n".into(),
            Some(2),
            Some(StatusIcon::Robot),
            Some("15".into()),
        );
        rt(a.clone());
        // Item, then the option tags and values in the WIT's order.
        assert_eq!(a.to_bytes(), vec![1, b'n', 1, 2, 1, 2, 1, 2, b'1', b'5']);
        rt::<SetStatusIconArgs>(("n".into(), None, None, None));
        // An unknown icon inside the arguments refuses the whole call.
        assert!(SetStatusIconArgs::from_bytes(&[1, b'n', 0, 1, 11, 0]).is_err());
        rt::<SetStatusIconResult>(Ok(()));
        rt::<SetStatusIconResult>(Err(WitError::Invalid("x".into())));
        assert!(names::HOST.iter().all(|n| n.starts_with("ui2.")));
    }

    /// Broken, an older host's "unknown function" answer would read as
    /// success, or would not be recognisable for a service to go on.
    #[test]
    fn an_older_host_answer_is_an_error_a_service_can_recognise() {
        assert_eq!(
            unit_result(
                names::SET_STATUS_ICON,
                Ok(Response::Returned(Ok::<(), WitError>(()).to_bytes()))
            ),
            Ok(())
        );
        let e = unit_result(
            names::SET_STATUS_ICON,
            Ok(Response::Failed(
                "unknown function ui2.set-status-icon".into(),
            )),
        )
        .unwrap_err();
        assert!(is_unknown_function(&e), "{e:?}");
        let e = unit_result(names::SET_STATUS_ICON, Ok(Response::Returned(vec![7]))).unwrap_err();
        assert!(!is_unknown_function(&e));
        assert!(matches!(e, WitError::Other(m) if m.starts_with("ui2.set-status-icon: ")));
        assert!(!is_unknown_function(&WitError::Invalid(
            "status item \"x\" is not declared".into()
        )));
    }
}
