//! `guest.on-events` as this plugin reads it (`events.event` of
//! `crates/plugin-api/wit/events.wit`; encoding `crates/plugin-rpc/WIRE.md`
//! section 5): the focus, folders and end of panes, changed settings, lost
//! events. The other kinds are read past, so that a batch that holds one is
//! still understood.

use crabitty_plugin_rpc::remote::PaneInfo;
use crabitty_plugin_rpc::value::{Reader, Value, ValueError, Writer};

/// `events.kinds`: `panes`.
pub const PANES: u8 = 1;
/// `events.kinds`: `pane-state`.
pub const PANE_STATE: u8 = 1 << 1;
/// `events.kinds`: `settings`.
pub const SETTINGS: u8 = 1 << 5;

/// One event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// `pane-closed`.
    Closed(u64),
    /// `pane-focused`.
    Focused(u64),
    /// `cwd-changed`. The folder is not kept: the pane is asked, because
    /// the event does not say which computer the folder is on.
    Folder(u64),
    /// `settings-changed`.
    Settings,
    /// `lost`: some events were dropped.
    Lost,
    /// Any other.
    Other,
}

fn event(r: &mut Reader<'_>) -> Result<Event, ValueError> {
    Ok(match r.case(13)? {
        0 => {
            PaneInfo::decode(r)?;
            Event::Other
        }
        1 => Event::Closed(r.u64()?),
        2 => Event::Focused(r.u64()?),
        3 => {
            r.u64()?;
            r.string()?;
            Event::Other
        }
        4 => {
            let pane = r.u64()?;
            r.string()?;
            Event::Folder(pane)
        }
        5 => {
            for _ in 0..3 {
                r.u64()?;
            }
            Option::<String>::decode(r)?;
            Option::<String>::decode(r)?;
            Option::<i32>::decode(r)?;
            Option::<u64>::decode(r)?;
            r.u64()?;
            Option::<u64>::decode(r)?;
            Event::Other
        }
        6 => {
            r.u64()?;
            Vec::<String>::decode(r)?;
            Event::Other
        }
        7 => {
            r.u64()?;
            Event::Other
        }
        8 => Event::Settings,
        9 => {
            r.bool()?;
            Event::Other
        }
        10 => {
            r.byte()?;
            r.u64()?;
            Event::Lost
        }
        11 => {
            r.u64()?;
            r.u64()?;
            r.bytes()?;
            Event::Other
        }
        _ => {
            r.u64()?;
            r.u16()?;
            r.u16()?;
            r.bool()?;
            Event::Other
        }
    })
}

/// The arguments of `guest.on-events`.
///
/// # Errors
/// The bytes are not a batch of events.
pub fn decode_batch(args: &[u8]) -> Result<Vec<Event>, ValueError> {
    let mut r = Reader::new(args);
    let n = r.len(1)?;
    let mut out = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        out.push(event(&mut r)?);
    }
    r.finish()?;
    Ok(out)
}

/// Encodes a batch as the host does (tests; [`Event::Other`] becomes a
/// bell).
#[doc(hidden)]
#[must_use]
pub fn encode_batch(events: &[Event]) -> Vec<u8> {
    let mut w = Vec::new();
    w.uleb(events.len() as u64);
    for e in events {
        match e {
            Event::Closed(p) => {
                w.uleb(1);
                p.encode(&mut w);
            }
            Event::Focused(p) => {
                w.uleb(2);
                p.encode(&mut w);
            }
            Event::Folder(p) => {
                w.uleb(4);
                p.encode(&mut w);
                w.string("/w");
            }
            Event::Settings => w.uleb(8),
            Event::Lost => {
                w.uleb(10);
                w.byte(PANES);
                1u64.encode(&mut w);
            }
            Event::Other => {
                w.uleb(7);
                1u64.encode(&mut w);
            }
        }
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    // Broken, the mark would follow the wrong pane, or one event this
    // plugin does not use would cost it the whole batch.
    #[test]
    fn a_batch_is_read_whole() {
        let batch = [
            Event::Other,
            Event::Focused(7),
            Event::Folder(7),
            Event::Closed(300),
            Event::Lost,
            Event::Settings,
        ];
        let bytes = encode_batch(&batch);
        assert_eq!(decode_batch(&bytes).unwrap(), batch);
        assert!(decode_batch(&bytes[..bytes.len() - 1]).is_err());
        assert!(decode_batch(&[1, 13]).is_err(), "a kind that is unknown");
        // Kinds that are read past, field by field.
        let mut w = vec![4];
        w.push(0);
        PaneInfo {
            id: 1,
            cwd: Some("/w".into()),
            ..PaneInfo::default()
        }
        .encode(&mut w);
        w.push(3);
        (1u64, String::from("t")).encode(&mut w);
        w.push(9);
        w.bool(true);
        w.push(2);
        5u64.encode(&mut w);
        assert_eq!(
            decode_batch(&w).unwrap(),
            [Event::Other, Event::Other, Event::Other, Event::Focused(5)]
        );
    }
}
