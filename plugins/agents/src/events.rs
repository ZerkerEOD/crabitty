//! `guest.on-events` as this plugin reads it (`events.event` of
//! `crates/plugin-api/wit/events.wit`; encoding `crates/plugin-rpc/WIRE.md`
//! section 5): a finished command, changed settings, lost events. The
//! other kinds are not subscribed to; they are read past, so that a batch
//! that holds one is still understood.

use crabitty_plugin_rpc::remote::PaneInfo;
use crabitty_plugin_rpc::value::{Reader, Value, ValueError, Writer};

/// `events.kinds`: `commands`.
pub const COMMANDS: u8 = 1 << 2;
/// `events.kinds`: `settings`.
pub const SETTINGS: u8 = 1 << 5;

/// `events.command`, as far as the plugin uses it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Finished {
    /// The pane.
    pub pane: u64,
    /// In the session daemon: the session's id.
    pub window: u64,
    /// The command line as the terminal showed it.
    pub command_line: Option<String>,
    /// The folder it started in.
    pub cwd: Option<String>,
    /// When it started (ms since the epoch), if that was seen.
    pub started: Option<u64>,
    /// When it ended.
    pub finished: u64,
}

/// One event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// `command-finished`.
    Finished(Finished),
    /// `settings-changed`.
    SettingsChanged,
    /// `lost`: the kinds of events that were dropped.
    Lost(u8),
    /// Any other.
    Other,
}

fn event(r: &mut Reader<'_>) -> Result<Event, ValueError> {
    Ok(match r.case(13)? {
        0 => {
            PaneInfo::decode(r)?;
            Event::Other
        }
        1 | 2 | 7 => {
            r.u64()?;
            Event::Other
        }
        3 | 4 => {
            r.u64()?;
            r.string()?;
            Event::Other
        }
        5 => {
            let pane = r.u64()?;
            let _tab = r.u64()?;
            let window = r.u64()?;
            let command_line = Option::decode(r)?;
            let cwd = Option::decode(r)?;
            let _exit_code = Option::<i32>::decode(r)?;
            let started = Option::decode(r)?;
            let finished = r.u64()?;
            let _duration = Option::<u64>::decode(r)?;
            Event::Finished(Finished {
                pane,
                window,
                command_line,
                cwd,
                started,
                finished,
            })
        }
        6 => {
            r.u64()?;
            Vec::<String>::decode(r)?;
            Event::Other
        }
        8 => Event::SettingsChanged,
        9 => {
            r.bool()?;
            Event::Other
        }
        10 => {
            let kinds = r.byte()?;
            r.u64()?;
            Event::Lost(kinds)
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
pub fn encode_batch(events: &[Event]) -> Vec<u8> {
    let mut w = Vec::new();
    w.uleb(events.len() as u64);
    for e in events {
        match e {
            Event::Finished(f) => {
                w.uleb(5);
                f.pane.encode(&mut w);
                0u64.encode(&mut w);
                f.window.encode(&mut w);
                f.command_line.encode(&mut w);
                f.cwd.encode(&mut w);
                Some(0i32).encode(&mut w);
                f.started.encode(&mut w);
                f.finished.encode(&mut w);
                f.started
                    .map(|s| f.finished.saturating_sub(s))
                    .encode(&mut w);
            }
            Event::SettingsChanged => w.uleb(8),
            Event::Lost(k) => {
                w.uleb(10);
                w.byte(*k);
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

    /// Broken, the plugin would read a finished command's fields out of
    /// order, or lose a whole batch over an event it does not use.
    #[test]
    fn a_batch_is_read_whole() {
        let done = Finished {
            pane: 7,
            window: 3,
            command_line: Some("claude -p hi".into()),
            cwd: Some("/w".into()),
            started: Some(1000),
            finished: 2500,
        };
        let batch = vec![
            Event::Other,
            Event::Finished(done),
            Event::Lost(COMMANDS),
            Event::SettingsChanged,
        ];
        assert_eq!(decode_batch(&encode_batch(&batch)).unwrap(), batch);
        let bytes = encode_batch(&batch);
        assert!(decode_batch(&bytes[..bytes.len() - 1]).is_err());
        assert!(decode_batch(&[1, 13]).is_err(), "a kind that is unknown");
    }
}
