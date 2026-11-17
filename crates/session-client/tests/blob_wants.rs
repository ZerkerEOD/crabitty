//! Threat-model item 26: a hostile daemon cannot make the client hold
//! blob wants no mirror waits for. A snapshot whose deferred image needs a
//! blob makes the link want it (and request it once the push grace passes,
//! `blobs::PUSH_GRACE`); when a replacing snapshot no longer needs it, or
//! the pane is gone, the want is dropped before the grace ends and the
//! blob is never requested.

mod support;

use std::time::{Duration, Instant};

use hermitty_session_client::blobs::PUSH_GRACE;
use hermitty_session_proto::ids::{Instance, PaneId};
use hermitty_session_proto::msg::{ControlMsg, GoneReason, Role, SnapshotMode, StreamMsg};
use hermitty_session_proto::snapshot::{EncodeOptions, encode};
use hermitty_session_proto::{Message, features};
use hermitty_vt_core::Terminal;
use hermitty_vt_core::snapshot::SaveOptions;
use support::{FakeDaemon, attach, doc, snapshot};

const PANE: PaneId = PaneId(100);

/// A kitty graphics transmission (`a=t`, raw RGBA, stored unplaced).
fn transmit(id: u32, side: u32) -> Vec<u8> {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let px = vec![u8::try_from(id).unwrap_or(1); (side * side * 4) as usize];
    let mut b64 = String::new();
    for c in px.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            b64.push(if i <= c.len() {
                char::from(A[((n >> (18 - 6 * i)) & 63) as usize])
            } else {
                '='
            });
        }
    }
    format!("\x1b_Ga=t,f=32,s={side},v={side},i={id},q=2;{b64}\x1b\\").into_bytes()
}

/// A byte-mode snapshot at `seq` of an engine holding image `id`, its
/// pixels left out (a blob the client must fetch); and that blob's hash.
fn image_snapshot(id: u32, seq: u64) -> (Message, [u8; 32]) {
    let mut t = Terminal::new(hermitty_vt_core::Config::default());
    t.advance(&transmit(id, 8));
    let e = encode(
        &t.save_state(&SaveOptions::default()),
        &t.engine_params(),
        &EncodeOptions {
            history_rows: None,
            inline_images: false,
            seq,
            input_ack: 0,
        },
    )
    .expect("snapshot");
    assert_eq!(e.blobs.len(), 1, "one deferred image");
    let hash = e.blobs[0].0.sha256;
    let m = Message::Stream(StreamMsg::Snapshot {
        pane: PANE,
        instance: Instance(1),
        seq,
        mode: SnapshotMode::Bytes,
        input_ack: 0,
        container: e.bytes,
    });
    (m, hash)
}

/// Every `BlobRequest` the client sends within `window`.
fn requests(d: &mut FakeDaemon, window: Duration) -> Vec<[u8; 32]> {
    let end = Instant::now() + window;
    let mut out = Vec::new();
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return out;
        }
        if let Some(Message::Control(ControlMsg::BlobRequest { hash })) = d.recv(left) {
            out.push(hash);
        }
    }
}

#[test]
fn a_wanted_blob_is_requested_after_the_push_grace() {
    let (_link, mut d, _w) = attach(features::IMAGES, doc(1, 1), Role::ReadWrite);
    let (m, hash) = image_snapshot(1, 0);
    d.send(m);
    assert_eq!(
        requests(&mut d, PUSH_GRACE * 3),
        vec![hash],
        "the reference case: wanted, not pushed, requested once"
    );
}

#[test]
fn a_replacing_snapshot_drops_the_wants_it_no_longer_needs() {
    let (_link, mut d, _w) = attach(features::IMAGES, doc(1, 1), Role::ReadWrite);
    let (m, hash) = image_snapshot(1, 0);
    d.send(m);
    // Before the grace ends: a snapshot without that image.
    d.send(snapshot(PANE, Instance(1), 10));
    let asked = requests(&mut d, PUSH_GRACE * 3);
    assert!(!asked.contains(&hash), "{asked:?}");
}

#[test]
fn a_gone_pane_drops_its_wants() {
    let (_link, mut d, _w) = attach(features::IMAGES, doc(1, 1), Role::ReadWrite);
    let (m, hash) = image_snapshot(1, 0);
    d.send(m);
    d.send(Message::Stream(StreamMsg::PaneGone {
        pane: PANE,
        reason: GoneReason::Closed,
    }));
    let asked = requests(&mut d, PUSH_GRACE * 3);
    assert!(!asked.contains(&hash), "{asked:?}");
}
