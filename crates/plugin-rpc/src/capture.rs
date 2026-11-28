//! Rust shapes of the API 1.3 capture and channel types the service RPC
//! carries (the worlds `plugin-ext3` and `service-ext3`: interfaces
//! `capture`, `capture-guest` and `channels3` of
//! `crates/plugin-api/wit/capture.wit`). Field and case order follow the
//! WIT exactly; the encoding is [`crate::value`]; `WIRE.md` 5.6 lists the
//! functions and `tests/fixtures/` pins one request and one response of
//! each.
//!
//! These are shapes only: they decode what the other side sent without
//! applying the limits the WIT states (the side that produces a value
//! keeps to them; the side that stores or shows it checks them). Nothing
//! here changes the frames, the control channel or
//! [`crate::PROTOCOL_VERSION`].

use crate::api::WitError;
use crate::value::{Reader, Value, ValueError, Writer};

/// Function names of capture and host channels in API 1.3
/// (`<interface>.<function>`, as in the WIT).
pub mod names {
    /// `capture.run-info` (plugin → host).
    pub const RUN_INFO: &str = "capture.run-info";
    /// `capture.set-capture` (plugin → host).
    pub const SET_CAPTURE: &str = "capture.set-capture";
    /// `channels3.open-host` (plugin → host). The channel it answers is
    /// used with `channels.send`, `channels.close` and
    /// `channels-guest.on-channel`, as one from `channels.open`.
    pub const OPEN_HOST: &str = "channels3.open-host";
    /// `channels3.close-detail` (plugin → host): why a channel opened with
    /// `open-host` closed, once.
    pub const CLOSE_DETAIL: &str = "channels3.close-detail";
    /// `capture-guest.on-capture-events` (host → plugin).
    pub const ON_CAPTURE_EVENTS: &str = "capture-guest.on-capture-events";

    /// The capture and channel functions a service may call (WIRE.md 5.6),
    /// in WIT order.
    pub const HOST: &[&str] = &[RUN_INFO, SET_CAPTURE, OPEN_HOST, CLOSE_DETAIL];

    /// The optional capture export the host may call. A service that does
    /// not implement it answers `failed` (status 1), which the host treats
    /// as "not provided".
    pub const GUEST: &[&str] = &[ON_CAPTURE_EVENTS];
}

/// Most bytes of one `data` event.
pub const MAX_DATA_BYTES: usize = 64 * 1024;
/// Most events in one `on-capture-events` batch.
pub const MAX_BATCH_EVENTS: usize = 256;
/// Most bytes of the `data` events of one batch together.
pub const MAX_BATCH_BYTES: usize = 1 << 20;
/// Most bytes of the colour state of a `cut` event.
pub const MAX_SGR_BYTES: usize = 256;

/// `capture.host-kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostKind {
    /// `gui`: the application window's process.
    Gui,
    /// `daemon`: the session daemon.
    Daemon,
}

impl Value for HostKind {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(match self {
            Self::Gui => 0,
            Self::Daemon => 1,
        });
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(2)? {
            0 => Self::Gui,
            _ => Self::Daemon,
        })
    }
}

/// `capture.run-details`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunDetails {
    /// `run`: 16 hexadecimal digits, one per process run.
    pub run: String,
    /// `host`.
    pub host: HostKind,
    /// `machine`.
    pub machine: String,
    /// `user`.
    pub user: String,
    /// `uid`.
    pub uid: Option<u32>,
    /// `pid`.
    pub pid: u32,
    /// `exe`.
    pub exe: String,
    /// `dev-build`.
    pub dev_build: bool,
}

impl Value for RunDetails {
    fn encode(&self, w: &mut Vec<u8>) {
        w.string(&self.run);
        self.host.encode(w);
        w.string(&self.machine);
        w.string(&self.user);
        self.uid.encode(w);
        self.pid.encode(w);
        w.string(&self.exe);
        w.bool(self.dev_build);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            run: r.string()?,
            host: HostKind::decode(r)?,
            machine: r.string()?,
            user: r.string()?,
            uid: Option::decode(r)?,
            pid: r.u32()?,
            exe: r.string()?,
            dev_build: r.bool()?,
        })
    }
}

/// `capture.fullscreen-mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullscreenMode {
    /// `marker`: time and byte count only.
    Marker,
    /// `keep`: the bytes, like any other output.
    Keep,
}

impl Value for FullscreenMode {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(match self {
            Self::Marker => 0,
            Self::Keep => 1,
        });
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(2)? {
            0 => Self::Marker,
            _ => Self::Keep,
        })
    }
}

/// `capture.capture-options`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureOptions {
    /// `head-bytes`.
    pub head_bytes: u32,
    /// `tail-bytes`.
    pub tail_bytes: u32,
    /// `fullscreen`.
    pub fullscreen: FullscreenMode,
    /// `unmarked`: panes without shell integration are captured as slices.
    pub unmarked: bool,
}

impl Value for CaptureOptions {
    fn encode(&self, w: &mut Vec<u8>) {
        self.head_bytes.encode(w);
        self.tail_bytes.encode(w);
        self.fullscreen.encode(w);
        w.bool(self.unmarked);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            head_bytes: r.u32()?,
            tail_bytes: r.u32()?,
            fullscreen: FullscreenMode::decode(r)?,
            unmarked: r.bool()?,
        })
    }
}

/// `capture-guest.command-begin`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandBegin {
    /// `capture`: names the command in later events; unique in the run.
    pub capture: u64,
    /// `run`.
    pub run: String,
    /// `pane`.
    pub pane: u64,
    /// `tab`.
    pub tab: u64,
    /// `window`.
    pub window: u64,
    /// `cmd`: counts the pane's commands.
    pub cmd: u64,
    /// `session`.
    pub session: Option<u64>,
    /// `session-name`.
    pub session_name: Option<String>,
    /// `window-title`.
    pub window_title: Option<String>,
    /// `tab-title`.
    pub tab_title: Option<String>,
    /// `command`.
    pub command: Option<String>,
    /// `cwd`.
    pub cwd: Option<String>,
    /// `host`.
    pub host: Option<String>,
    /// `profile`.
    pub profile: Option<String>,
    /// `user`.
    pub user: Option<String>,
    /// `started` (ms since the epoch).
    pub started: u64,
    /// `cols`.
    pub cols: u16,
    /// `rows`.
    pub rows: u16,
}

impl Value for CommandBegin {
    fn encode(&self, w: &mut Vec<u8>) {
        self.capture.encode(w);
        w.string(&self.run);
        self.pane.encode(w);
        self.tab.encode(w);
        self.window.encode(w);
        self.cmd.encode(w);
        self.session.encode(w);
        self.session_name.encode(w);
        self.window_title.encode(w);
        self.tab_title.encode(w);
        self.command.encode(w);
        self.cwd.encode(w);
        self.host.encode(w);
        self.profile.encode(w);
        self.user.encode(w);
        self.started.encode(w);
        self.cols.encode(w);
        self.rows.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            capture: r.u64()?,
            run: r.string()?,
            pane: r.u64()?,
            tab: r.u64()?,
            window: r.u64()?,
            cmd: r.u64()?,
            session: Option::decode(r)?,
            session_name: Option::decode(r)?,
            window_title: Option::decode(r)?,
            tab_title: Option::decode(r)?,
            command: Option::decode(r)?,
            cwd: Option::decode(r)?,
            host: Option::decode(r)?,
            profile: Option::decode(r)?,
            user: Option::decode(r)?,
            started: r.u64()?,
            cols: r.u16()?,
            rows: r.u16()?,
        })
    }
}

/// `capture-guest.end-state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndState {
    /// `finished`: the shell's end mark.
    Finished,
    /// `superseded`: a new command started without an end mark.
    Superseded,
    /// `pane-exited`.
    PaneExited,
}

impl Value for EndState {
    fn encode(&self, w: &mut Vec<u8>) {
        w.uleb(match self {
            Self::Finished => 0,
            Self::Superseded => 1,
            Self::PaneExited => 2,
        });
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(3)? {
            0 => Self::Finished,
            1 => Self::Superseded,
            _ => Self::PaneExited,
        })
    }
}

/// `capture-guest.command-end`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandEnd {
    /// `capture`.
    pub capture: u64,
    /// `pane`.
    pub pane: u64,
    /// `state`.
    pub state: EndState,
    /// `exit`.
    pub exit: Option<i32>,
    /// `finished` (ms since the epoch).
    pub finished: u64,
    /// `total-bytes`: every byte the command wrote, kept or not.
    pub total_bytes: u64,
    /// `typed-by`.
    pub typed_by: Vec<String>,
}

impl Value for CommandEnd {
    fn encode(&self, w: &mut Vec<u8>) {
        self.capture.encode(w);
        self.pane.encode(w);
        self.state.encode(w);
        self.exit.encode(w);
        self.finished.encode(w);
        self.total_bytes.encode(w);
        self.typed_by.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            capture: r.u64()?,
            pane: r.u64()?,
            state: EndState::decode(r)?,
            exit: Option::decode(r)?,
            finished: r.u64()?,
            total_bytes: r.u64()?,
            typed_by: Vec::decode(r)?,
        })
    }
}

/// `capture-guest.output-data`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputData {
    /// `capture`.
    pub capture: u64,
    /// `pane`.
    pub pane: u64,
    /// `ms` since the begin.
    pub ms: u32,
    /// `bytes` (at most [`MAX_DATA_BYTES`]).
    pub bytes: Vec<u8>,
}

impl Value for OutputData {
    fn encode(&self, w: &mut Vec<u8>) {
        self.capture.encode(w);
        self.pane.encode(w);
        self.ms.encode(w);
        w.bytes(&self.bytes);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            capture: r.u64()?,
            pane: r.u64()?,
            ms: r.u32()?,
            bytes: r.bytes()?,
        })
    }
}

/// `capture-guest.output-cut`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputCut {
    /// `capture`.
    pub capture: u64,
    /// `pane`.
    pub pane: u64,
    /// `skipped`: bytes not kept.
    pub skipped: u64,
    /// `sgr`: the colour state to apply before what follows (at most
    /// [`MAX_SGR_BYTES`]).
    pub sgr: Vec<u8>,
}

impl Value for OutputCut {
    fn encode(&self, w: &mut Vec<u8>) {
        self.capture.encode(w);
        self.pane.encode(w);
        self.skipped.encode(w);
        w.bytes(&self.sgr);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            capture: r.u64()?,
            pane: r.u64()?,
            skipped: r.u64()?,
            sgr: r.bytes()?,
        })
    }
}

/// `capture-guest.fullscreen-span`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FullscreenSpan {
    /// `capture`.
    pub capture: u64,
    /// `pane`.
    pub pane: u64,
    /// `ms`: how long it ran.
    pub ms: u64,
    /// `bytes`: how many bytes it wrote.
    pub bytes: u64,
}

impl Value for FullscreenSpan {
    fn encode(&self, w: &mut Vec<u8>) {
        self.capture.encode(w);
        self.pane.encode(w);
        self.ms.encode(w);
        self.bytes.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            capture: r.u64()?,
            pane: r.u64()?,
            ms: r.u64()?,
            bytes: r.u64()?,
        })
    }
}

/// `capture-guest.pane-resize`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaneResize {
    /// `capture`.
    pub capture: u64,
    /// `pane`.
    pub pane: u64,
    /// `cols`.
    pub cols: u16,
    /// `rows`.
    pub rows: u16,
}

impl Value for PaneResize {
    fn encode(&self, w: &mut Vec<u8>) {
        self.capture.encode(w);
        self.pane.encode(w);
        self.cols.encode(w);
        self.rows.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            capture: r.u64()?,
            pane: r.u64()?,
            cols: r.u16()?,
            rows: r.u16()?,
        })
    }
}

/// `capture-guest.elevation`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Elevation {
    /// `capture`.
    pub capture: u64,
    /// `pane`.
    pub pane: u64,
    /// `how`: `root`, `user:<name>`, `requested` or `root-shell`.
    pub how: String,
    /// `by`.
    pub by: Option<String>,
}

impl Value for Elevation {
    fn encode(&self, w: &mut Vec<u8>) {
        self.capture.encode(w);
        self.pane.encode(w);
        w.string(&self.how);
        self.by.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            capture: r.u64()?,
            pane: r.u64()?,
            how: r.string()?,
            by: Option::decode(r)?,
        })
    }
}

/// `capture-guest.slice-begin`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SliceBegin {
    /// `capture`.
    pub capture: u64,
    /// `pane`.
    pub pane: u64,
    /// `run`.
    pub run: String,
    /// `started` (ms since the epoch).
    pub started: u64,
    /// `cols`.
    pub cols: u16,
    /// `rows`.
    pub rows: u16,
}

impl Value for SliceBegin {
    fn encode(&self, w: &mut Vec<u8>) {
        self.capture.encode(w);
        self.pane.encode(w);
        w.string(&self.run);
        self.started.encode(w);
        self.cols.encode(w);
        self.rows.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            capture: r.u64()?,
            pane: r.u64()?,
            run: r.string()?,
            started: r.u64()?,
            cols: r.u16()?,
            rows: r.u16()?,
        })
    }
}

/// `capture-guest.slice-finish`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SliceFinish {
    /// `capture`.
    pub capture: u64,
    /// `pane`.
    pub pane: u64,
    /// `finished` (ms since the epoch).
    pub finished: u64,
    /// `total-bytes`.
    pub total_bytes: u64,
}

impl Value for SliceFinish {
    fn encode(&self, w: &mut Vec<u8>) {
        self.capture.encode(w);
        self.pane.encode(w);
        self.finished.encode(w);
        self.total_bytes.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            capture: r.u64()?,
            pane: r.u64()?,
            finished: r.u64()?,
            total_bytes: r.u64()?,
        })
    }
}

/// `capture-guest.lost-output`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LostOutput {
    /// `pane`.
    pub pane: u64,
    /// `capture`, when known.
    pub capture: Option<u64>,
    /// `bytes`.
    pub bytes: u64,
}

impl Value for LostOutput {
    fn encode(&self, w: &mut Vec<u8>) {
        self.pane.encode(w);
        self.capture.encode(w);
        self.bytes.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            pane: r.u64()?,
            capture: Option::decode(r)?,
            bytes: r.u64()?,
        })
    }
}

/// `capture-guest.capture-event`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureEvent {
    /// `begin(command-begin)` (boxed: by far the largest case).
    Begin(Box<CommandBegin>),
    /// `data(output-data)`.
    Data(OutputData),
    /// `cut(output-cut)`.
    Cut(OutputCut),
    /// `fullscreen(fullscreen-span)`.
    Fullscreen(FullscreenSpan),
    /// `resize(pane-resize)`.
    Resize(PaneResize),
    /// `end(command-end)`.
    End(CommandEnd),
    /// `elevated(elevation)`.
    Elevated(Elevation),
    /// `slice(slice-begin)`.
    Slice(SliceBegin),
    /// `slice-end(slice-finish)`.
    SliceEnd(SliceFinish),
    /// `lost(lost-output)`.
    Lost(LostOutput),
}

impl Value for CaptureEvent {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Begin(v) => {
                w.uleb(0);
                v.encode(w);
            }
            Self::Data(v) => {
                w.uleb(1);
                v.encode(w);
            }
            Self::Cut(v) => {
                w.uleb(2);
                v.encode(w);
            }
            Self::Fullscreen(v) => {
                w.uleb(3);
                v.encode(w);
            }
            Self::Resize(v) => {
                w.uleb(4);
                v.encode(w);
            }
            Self::End(v) => {
                w.uleb(5);
                v.encode(w);
            }
            Self::Elevated(v) => {
                w.uleb(6);
                v.encode(w);
            }
            Self::Slice(v) => {
                w.uleb(7);
                v.encode(w);
            }
            Self::SliceEnd(v) => {
                w.uleb(8);
                v.encode(w);
            }
            Self::Lost(v) => {
                w.uleb(9);
                v.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(10)? {
            0 => Self::Begin(Box::new(CommandBegin::decode(r)?)),
            1 => Self::Data(OutputData::decode(r)?),
            2 => Self::Cut(OutputCut::decode(r)?),
            3 => Self::Fullscreen(FullscreenSpan::decode(r)?),
            4 => Self::Resize(PaneResize::decode(r)?),
            5 => Self::End(CommandEnd::decode(r)?),
            6 => Self::Elevated(Elevation::decode(r)?),
            7 => Self::Slice(SliceBegin::decode(r)?),
            8 => Self::SliceEnd(SliceFinish::decode(r)?),
            _ => Self::Lost(LostOutput::decode(r)?),
        })
    }
}

/// Result of `capture.run-info` (no arguments).
pub type RunInfoResult = Result<RunDetails, WitError>;
/// Arguments of `capture.set-capture`: on, options.
pub type SetCaptureArgs = (bool, CaptureOptions);
/// Result of `capture.set-capture`.
pub type SetCaptureResult = Result<(), WitError>;
/// Arguments of `channels3.open-host`: host alias (`none`: the local
/// session daemon), plugin id, channel name.
pub type OpenHostArgs = (Option<String>, String, String);
/// Result of `channels3.open-host`: the channel.
pub type OpenHostResult = Result<u64, WitError>;
/// Arguments of `channels3.close-detail`: the channel.
pub type CloseDetailArgs = (u64,);
/// Result of `channels3.close-detail`: one sentence (at most 256
/// characters), or `none`.
pub type CloseDetailResult = Option<String>;
/// Arguments of `capture-guest.on-capture-events` (no result).
pub type OnCaptureEventsArgs = (Vec<CaptureEvent>,);

#[cfg(test)]
mod tests {
    use super::*;

    fn rt<T: Value + PartialEq + std::fmt::Debug>(v: T) {
        assert_eq!(T::from_bytes(&v.to_bytes()), Ok(v));
    }

    /// `channels3.close-detail`: the channel there, a sentence or nothing
    /// back; a truncated answer is refused.
    #[test]
    fn close_detail_round_trips() {
        rt::<CloseDetailArgs>((12,));
        rt::<CloseDetailResult>(Some("prox1 has no session service.".into()));
        rt::<CloseDetailResult>(None);
        let mut b = Some("x".to_owned()).to_bytes();
        b.pop();
        assert!(CloseDetailResult::from_bytes(&b).is_err());
    }

    #[test]
    fn round_trips_and_refusals() {
        rt(RunDetails {
            run: "0123456789abcdef".into(),
            host: HostKind::Daemon,
            machine: "m".into(),
            user: "u".into(),
            uid: Some(1000),
            pid: 42,
            exe: "/usr/bin/x".into(),
            dev_build: true,
        });
        rt(CaptureOptions {
            head_bytes: 512 * 1024,
            tail_bytes: 512 * 1024,
            fullscreen: FullscreenMode::Keep,
            unmarked: false,
        });
        let events = vec![
            CaptureEvent::Begin(Box::new(CommandBegin {
                capture: 1,
                command: Some("ls".into()),
                ..CommandBegin::default()
            })),
            CaptureEvent::Data(OutputData {
                capture: 1,
                pane: 2,
                ms: 3,
                bytes: vec![0x1b, b'[', b'm'],
            }),
            CaptureEvent::Cut(OutputCut {
                capture: 1,
                pane: 2,
                skipped: 9,
                sgr: b"\x1b[1m".to_vec(),
            }),
            CaptureEvent::Fullscreen(FullscreenSpan::default()),
            CaptureEvent::Resize(PaneResize::default()),
            CaptureEvent::End(CommandEnd {
                capture: 1,
                pane: 2,
                state: EndState::PaneExited,
                exit: Some(-1),
                finished: 4,
                total_bytes: 5,
                typed_by: vec!["local".into()],
            }),
            CaptureEvent::Elevated(Elevation {
                how: "root".into(),
                by: Some("sudo".into()),
                ..Elevation::default()
            }),
            CaptureEvent::Slice(SliceBegin::default()),
            CaptureEvent::SliceEnd(SliceFinish::default()),
            CaptureEvent::Lost(LostOutput {
                pane: 2,
                capture: None,
                bytes: 7,
            }),
        ];
        rt(events.clone());
        rt((events,));
        // Unknown cases and trailing bytes are refused.
        assert!(HostKind::from_bytes(&[2]).is_err());
        assert!(FullscreenMode::from_bytes(&[2]).is_err());
        assert!(EndState::from_bytes(&[3]).is_err());
        assert!(CaptureEvent::from_bytes(&[10]).is_err());
        assert!(HostKind::from_bytes(&[0, 0]).is_err());
        // `bool` is one byte, 0 or 1.
        assert!(CaptureOptions::from_bytes(&[0, 0, 0, 2]).is_err());
        assert!(
            names::HOST
                .iter()
                .all(|n| n.starts_with("capture.") || n.starts_with("channels3."))
        );
        assert!(names::GUEST.iter().all(|n| n.starts_with("capture-guest.")));
    }
}
