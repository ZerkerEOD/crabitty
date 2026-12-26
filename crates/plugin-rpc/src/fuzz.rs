//! Fuzz target bodies (spec 14.2: "RPC frames and control messages"),
//! shared by the cargo-fuzz binaries in `fuzz/` and the stable mutation
//! test `tests/wire_mutation.rs`, which also replays `fuzz/seeds/` and
//! `fuzz/regressions/`. Each body must never panic on any input; the
//! assertions inside are the invariants.

use crate::api::{
    Activation, Command, FsOpenArgs, FsReplaceArgs, FsStatResult, Output, RunActionArgs, WitError,
};
use crate::call::{Assembled, Assembler, Response, Side, parse_request};
use crate::value::Value;
use crate::{Control, FrameDecoder, MAX_FRAME};

fn round_trip<T: Value + PartialEq + std::fmt::Debug>(bytes: &[u8]) {
    if let Ok(v) = T::from_bytes(bytes) {
        let again = T::from_bytes(&v.to_bytes());
        assert_eq!(again.as_ref(), Ok(&v), "value round trip");
    }
}

/// One input: the first byte picks the decoder, the rest is its input.
pub fn wire(data: &[u8]) {
    let Some((&sel, rest)) = data.split_first() else {
        return;
    };
    match sel % 5 {
        0 => frames(rest),
        1 => control(rest),
        2 => calls(rest),
        3 => values(rest),
        _ => assemble(rest),
    }
}

/// The frame decoder, fed in pieces whose sizes the input chooses.
fn frames(data: &[u8]) {
    let mut d = FrameDecoder::new();
    let mut pos = 0;
    let mut step = 1 + data.first().copied().unwrap_or(0) as usize;
    while pos < data.len() {
        let end = (pos + step).min(data.len());
        d.push(&data[pos..end]);
        pos = end;
        step = 1 + (step * 7 + 3) % 61;
        loop {
            match d.next_frame() {
                Ok(Some(f)) => {
                    assert!(f.payload.len() <= MAX_FRAME);
                    let mut out = Vec::new();
                    f.encode_into(&mut out).expect("a decoded frame re-encodes");
                    let mut d2 = FrameDecoder::new();
                    d2.push(&out);
                    assert_eq!(d2.next_frame(), Ok(Some(f)));
                }
                Ok(None) => break,
                Err(_) => return,
            }
        }
    }
}

fn control(data: &[u8]) {
    if let Ok(c) = Control::decode(data) {
        let enc = c.encode();
        // Control messages have exactly one encoding.
        assert_eq!(enc, data, "control encoding is canonical");
        let _ = crate::check_ready(0, &c, |_| true);
    }
}

fn calls(data: &[u8]) {
    if let Ok((name, args)) = parse_request(data) {
        assert!(!name.is_empty() && name.len() <= crate::call::MAX_NAME);
        assert!(args.len() < data.len());
    }
    if let Ok(r) = Response::parse(data) {
        assert_eq!(Response::parse(&r.payload()), Ok(r));
    }
}

fn values(data: &[u8]) {
    round_trip::<FsOpenArgs>(data);
    round_trip::<FsReplaceArgs>(data);
    round_trip::<FsStatResult>(data);
    round_trip::<Command>(data);
    round_trip::<Output>(data);
    round_trip::<Activation>(data);
    round_trip::<RunActionArgs>(data);
    round_trip::<WitError>(data);
    round_trip::<Result<u32, WitError>>(data);
    round_trip::<Vec<String>>(data);
    round_trip::<(u32, i32, i64, (u64, bool))>(data);
    // API 1.1 (remote sessions).
    use crate::remote as r;
    round_trip::<r::OnBusEventsArgs>(data);
    round_trip::<r::OnHookArgs>(data);
    round_trip::<r::HookReply>(data);
    round_trip::<r::OnChannelArgs>(data);
    round_trip::<r::OnChannelPeerArgs>(data);
    round_trip::<r::NotifyDeliverArgs>(data);
    round_trip::<r::NotifyDeliverResult>(data);
    round_trip::<r::SessionsListResult>(data);
    round_trip::<r::PaneInfo2Result>(data);
    round_trip::<r::OpenInSessionArgs>(data);
    round_trip::<r::Terminal2SubscribeArgs>(data);
    round_trip::<r::OnTerminalEventsArgs>(data);
    round_trip::<r::NetConnectArgs>(data);
    // API 1.3 (views, capture of command output, channels to a host).
    use crate::capture as c;
    use crate::views as v;
    round_trip::<v::OpenViewArgs>(data);
    round_trip::<v::InvalidateArgs>(data);
    round_trip::<v::SearchArgs>(data);
    round_trip::<v::SearchResult>(data);
    round_trip::<v::TimelineArgs>(data);
    round_trip::<v::TimelineResult>(data);
    round_trip::<v::DetailsResult>(data);
    round_trip::<v::OnViewActionArgs>(data);
    round_trip::<c::RunInfoResult>(data);
    round_trip::<c::SetCaptureArgs>(data);
    round_trip::<c::OpenHostArgs>(data);
    round_trip::<c::OnCaptureEventsArgs>(data);
    // API 1.4 (where a pane runs).
    round_trip::<crate::place::PanePlaceResult>(data);
    // API 1.6 (shares, quiet channels to a host, ssh panes).
    use crate::hosts as h;
    round_trip::<h::SharesReadArgs>(data);
    round_trip::<h::SharesReadResult>(data);
    round_trip::<h::OpenHostQuietArgs>(data);
    round_trip::<h::CloseKindResult>(data);
    round_trip::<h::OpenSshArgs>(data);
    round_trip::<h::SetProfiles2Args>(data);
    round_trip::<h::OnPaneViaArgs>(data);
    round_trip::<h::OnSshMarksFailedArgs>(data);
    // API 1.7 (an icon and a short text for a status item).
    round_trip::<crate::status::SetStatusIconArgs>(data);
    round_trip::<crate::status::SetStatusIconResult>(data);
    // API 1.8 (the plugin's own program, a pane's repository, `branch`).
    round_trip::<crate::own::OpenOwnProgramArgs>(data);
    round_trip::<crate::own::PaneStateResult>(data);
    round_trip::<crate::own::SetStatusIconArgs>(data);
}

/// Frames from the input driven through the call assembler of both sides.
fn assemble(data: &[u8]) {
    let mut d = FrameDecoder::new();
    d.push(data);
    let mut host = Assembler::new(Side::Plugin);
    let mut plugin = Assembler::new(Side::Host);
    let mut host_ok = true;
    let mut plugin_ok = true;
    while let Ok(Some(f)) = d.next_frame() {
        if f.channel == 0 {
            let _ = Control::decode(&f.payload);
            continue;
        }
        let ch = f.channel;
        // The host waits for responses on odd channels below 16.
        if host_ok {
            match host.push(f.clone(), |c| c % 2 == 1 && c < 16) {
                Ok(Assembled::Message(m)) => {
                    assert_eq!(m.channel, ch);
                    assert!(m.payload.len() <= crate::call::MAX_MESSAGE);
                }
                Ok(_) => {}
                Err(_) => host_ok = false,
            }
        }
        if plugin_ok {
            match plugin.push(f, |c| c % 2 == 0 && c < 16) {
                Ok(Assembled::Message(m)) => assert_eq!(m.channel, ch),
                Ok(_) => {}
                Err(_) => plugin_ok = false,
            }
        }
    }
}
