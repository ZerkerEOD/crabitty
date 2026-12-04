//! Rust shapes of the API 1.4 types the service RPC carries (the worlds
//! `plugin-ext4` and `service-ext4`: interface `sessions3` of
//! `crates/plugin-api/wit/remote.wit`). Field and case order follow the WIT
//! exactly; the encoding is [`crate::value`]; `WIRE.md` 5.7 lists the
//! function and `tests/fixtures/` pins one request and one response.
//!
//! Nothing here changes the frames, the control channel or
//! [`crate::PROTOCOL_VERSION`]: a new function is a new name (WIRE.md 8).

use crate::api::WitError;
use crate::value::{Reader, Value, ValueError, Writer};

/// Function names of API 1.4 (`<interface>.<function>`, as in the WIT).
pub mod names {
    /// `sessions3.pane-place` (plugin → host).
    pub const PANE_PLACE: &str = "sessions3.pane-place";

    /// The host functions a service may call in API 1.4 (WIRE.md 5.7), in
    /// WIT order.
    pub const HOST: &[&str] = &[PANE_PLACE];
}

/// `sessions3.service-link`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceLink {
    /// `this-service`: this computer's own service, of the account the
    /// window runs as.
    ThisService,
    /// `other-computer`: a service on another computer.
    OtherComputer,
    /// `other-account`: another account's service on this computer.
    OtherAccount,
}

impl Value for ServiceLink {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(match self {
            Self::ThisService => 0,
            Self::OtherComputer => 1,
            Self::OtherAccount => 2,
        });
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(3)? {
            0 => Self::ThisService,
            1 => Self::OtherComputer,
            _ => Self::OtherAccount,
        })
    }
}

/// `sessions3.service-pane`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServicePane {
    /// `session`: the session's id in the service.
    pub session: u64,
    /// `pane`: the pane's id in the service.
    pub pane: u64,
    /// `link`.
    pub link: ServiceLink,
    /// `read-only`.
    pub read_only: bool,
    /// `tmux`.
    pub tmux: bool,
}

impl Value for ServicePane {
    fn encode(&self, w: &mut Vec<u8>) {
        self.session.encode(w);
        self.pane.encode(w);
        self.link.encode(w);
        self.read_only.encode(w);
        self.tmux.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            session: r.u64()?,
            pane: r.u64()?,
            link: ServiceLink::decode(r)?,
            read_only: bool::decode(r)?,
            tmux: bool::decode(r)?,
        })
    }
}

/// `sessions3.place`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// `here`: a pane of this process (an ordinary window's).
    Here,
    /// `session(service-pane)`.
    Session(ServicePane),
}

impl Value for Place {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Here => w.uleb(0),
            Self::Session(s) => {
                w.uleb(1);
                s.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(2)? {
            0 => Self::Here,
            _ => Self::Session(ServicePane::decode(r)?),
        })
    }
}

/// Arguments of `sessions3.pane-place`.
pub type PanePlaceArgs = (u64,);
/// Result of `sessions3.pane-place`.
pub type PanePlaceResult = Result<Place, WitError>;

#[cfg(test)]
mod tests {
    use super::*;

    fn rt<T: Value + PartialEq + std::fmt::Debug>(v: T) {
        let b = v.to_bytes();
        assert_eq!(T::from_bytes(&b).unwrap(), v);
    }

    #[test]
    fn round_trips_and_refusals() {
        rt(Place::Here);
        for link in [
            ServiceLink::ThisService,
            ServiceLink::OtherComputer,
            ServiceLink::OtherAccount,
        ] {
            rt(Place::Session(ServicePane {
                session: 3,
                pane: u64::MAX,
                link,
                read_only: true,
                tmux: false,
            }));
        }
        rt::<PanePlaceResult>(Err(WitError::Gone));
        rt::<PanePlaceArgs>((9,));
        // The layout: case, then the record's fields in order.
        assert_eq!(
            Place::Session(ServicePane {
                session: 1,
                pane: 2,
                link: ServiceLink::OtherAccount,
                read_only: false,
                tmux: true,
            })
            .to_bytes(),
            vec![1, 1, 2, 2, 0, 1]
        );
        // Unknown cases, a `bool` other than 0 or 1 and trailing bytes are
        // refused.
        assert!(ServiceLink::from_bytes(&[3]).is_err());
        assert!(Place::from_bytes(&[2]).is_err());
        assert!(Place::from_bytes(&[1, 1, 2, 0, 2, 0]).is_err());
        assert!(Place::from_bytes(&[0, 0]).is_err());
        assert!(names::HOST.iter().all(|n| n.starts_with("sessions3.")));
    }
}
