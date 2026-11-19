//! `sessiond.limits.image_budget` (spec 4.5): the decoded bytes of every
//! image of the daemon. A daemon configured with a small budget caps each
//! pane's engine at it, so a pane evicts by the engine's own rule (inline
//! images spec 9: least recently used, unplaced images first), exactly as
//! an engine of that budget does on its own; and the process-wide decoder
//! never holds more decoded bytes than the budget, whatever the panes keep
//! (decodes beyond it fail).
//!
//! Its own test binary: the decoder is process-wide and takes the budget
//! of the first daemon started in the process.

mod support;

use std::time::Instant;

use crabitty_session_proto::ids::PaneId;
use crabitty_session_proto::intent::{Axis, Intent, IntentOutcome, Launch};
use crabitty_session_proto::msg::ClientKind;
use crabitty_sessiond::testing::{TestDaemon, TestOptions};
use crabitty_vt_core::graphics::ImageState;
use crabitty_vt_core::{Config, Size, Terminal};
use support::{Client, T};

const BUDGET: u64 = 16 << 20;
/// 512×512 RGBA: 1 MiB decoded, charged 2 MiB while its payload waits.
const SIDE: u32 = 512;

fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(char::from(A[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A kitty graphics transmission (`a=t`, raw RGBA, chunked) of image `id`.
fn transmit(id: u32) -> Vec<u8> {
    let px = vec![u8::try_from(id % 251).unwrap_or(0); (SIDE * SIDE * 4) as usize];
    let b64 = base64(&px);
    let chunks: Vec<&[u8]> = b64.as_bytes().chunks(4096).collect();
    let mut out = Vec::new();
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            out.extend_from_slice(
                format!("\x1b_Ga=t,f=32,s={SIDE},v={SIDE},i={id},q=2,m={more};").as_bytes(),
            );
        } else {
            out.extend_from_slice(format!("\x1b_Gm={more};").as_bytes());
        }
        out.extend_from_slice(c);
        out.extend_from_slice(b"\x1b\\");
    }
    out
}

fn applied(o: &IntentOutcome) -> bool {
    matches!(o, IntentOutcome::Applied { .. })
}

/// Image ids and states the daemon's engine of `p` holds.
fn images(td: &TestDaemon, p: PaneId) -> Vec<(u32, ImageState)> {
    let h = td.handle().panes().get(p).expect("pane");
    let pane = h.pane();
    let t = pane.lock();
    let mut v: Vec<(u32, ImageState)> = t.images().map(|i| (i.id, i.state)).collect();
    v.sort_unstable_by_key(|x| x.0);
    v
}

fn decoder_used() -> u64 {
    crabitty_image::Decoder::global().budget().used()
}

/// Waits until no image of `p` is still being decoded, checking the
/// decoder's budget at every look.
fn settled(td: &TestDaemon, p: PaneId) -> Vec<(u32, ImageState)> {
    let until = Instant::now() + T;
    loop {
        assert!(decoder_used() <= BUDGET, "decoded {} bytes", decoder_used());
        let v = images(td, p);
        if v.iter().all(|(_, s)| *s != ImageState::Pending) {
            return v;
        }
        assert!(
            Instant::now() < until,
            "decodes of pane {p:?} pending: {v:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn a_small_image_budget_caps_engines_and_the_decoder() {
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        config_toml: "sessiond.limits.image_budget = \"16MiB\"\n".into(),
        ..TestOptions::default()
    })
    .expect("daemon");
    let budget = crabitty_image::Decoder::global().budget();
    assert_eq!(
        budget.max(),
        BUDGET,
        "the decoder has the configured budget"
    );

    let mut c = Client::attach(&td, ClientKind::Gui, "img", true, 80, 24, |_| {});
    let first = *td.scripts().started().last().expect("a pane");
    {
        let h = td.handle().panes().get(first).expect("pane");
        let pane = h.pane();
        let t = pane.lock();
        assert_eq!(t.config().limits.images.max_memory_bytes, BUDGET);
    }

    // One pane: 20 images of 2 MiB charge each through an engine capped at
    // 16 MiB. It keeps exactly what an engine of that budget keeps.
    let mut cfg = Config {
        size: Size::new(80, 24),
        ..Config::default()
    };
    cfg.limits.images.max_memory_bytes = BUDGET;
    let mut reference = Terminal::new(cfg);
    for id in 1..=20 {
        let bytes = transmit(id);
        td.scripts().output(first, &bytes);
        reference.advance(&bytes);
    }
    let kept = settled(&td, first);
    let mut want: Vec<u32> = reference.images().map(|i| i.id).collect();
    want.sort_unstable();
    let got: Vec<u32> = kept.iter().map(|(id, _)| *id).collect();
    assert_eq!(got, want, "evicted as the engine's rule says");
    assert!(got.len() < 20, "some were evicted: {got:?}");
    assert!(!got.contains(&1), "the least recently used went first");
    {
        let h = td.handle().panes().get(first).expect("pane");
        let pane = h.pane();
        assert!(pane.lock().image_memory_bytes() <= BUDGET);
    }

    // Three panes, each keeping up to 16 MiB of charge (8 MiB decoded):
    // more than the daemon's budget together. The decoder never holds
    // more than the budget; the decodes beyond it fail.
    let mut panes = vec![first];
    for axis in [Axis::Horizontal, Axis::Vertical] {
        let core = c.core_of(first);
        let o = c.intent(Intent::Split {
            pane: PaneId(core.0),
            axis,
            launch: Launch::default(),
        });
        assert!(applied(&o), "{o:?}");
        panes.push(*td.scripts().started().last().expect("a pane"));
    }
    for (n, p) in panes.iter().enumerate() {
        for id in 0..10 {
            let id = 100 * (n as u32 + 1) + id;
            td.scripts().output(*p, &transmit(id));
            assert!(decoder_used() <= BUDGET, "decoded {} bytes", decoder_used());
        }
    }
    let mut failed = 0;
    for p in &panes {
        failed += settled(&td, *p)
            .iter()
            .filter(|(_, s)| *s == ImageState::Failed)
            .count();
    }
    assert!(decoder_used() <= BUDGET);
    assert!(failed > 0, "decodes beyond the budget fail");
}
