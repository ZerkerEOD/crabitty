//! The body of the `host_frames` fuzz target, shared by the cargo-fuzz
//! project (`fuzz/fuzz_targets/host_frames.rs` includes this file) and the
//! stable replay (`tests/fuzz_replay.rs`).
//!
//! The bytes are read three ways: as one frame body of a pane host's
//! control pipe, as a pipe name a claim may carry, and (split at NUL bytes)
//! as the three parts of a control pipe name the product makes. Input that
//! starts with two 0xff bytes is also stretched past the largest frame.
//!
//! A crash means one of these: a pane host or its holder panics on bytes
//! any process that can open the pipe wrote; a frame that was accepted
//! does not read back as the same message once written again, so two
//! processes of one build could read one frame two ways; a frame over the
//! largest frame size is read, or a message too large for a frame is
//! written; a message that holds a secret prints it; or the pipe name
//! check lets through a name that is not a local pipe, or refuses a name
//! the product makes itself.

use crabitty_pty::hostwire::{
    HostClaim, HostMsg, HostWireError, MAX_FRAME, MAX_PIPE_NAME, PIPE_PREFIX, TOKEN_LEN, Token,
    claim_ok, control_pipe_name, decode, encode, pipe_name_ok,
};

/// Runs every check on `data`.
pub fn check(data: &[u8]) {
    frame(data);
    if let Ok(text) = std::str::from_utf8(data) {
        pipe_name(text);
        made_name(text);
    }
    if data.len() >= 2 && data[0] == 0xff && data[1] == 0xff {
        oversize(data);
    }
}

/// `body` as one frame body: a refusal says why; an accepted message is
/// within the frame size, writes again as one frame whose length is right,
/// reads back as the same message, writes the same bytes a second time,
/// and never prints its secret.
fn frame(body: &[u8]) {
    let m = match decode(body) {
        Ok(m) => m,
        Err(e) => {
            assert!(!e.to_string().is_empty());
            return;
        }
    };
    assert!((1..=MAX_FRAME).contains(&body.len()));
    let f = encode(&m).expect("an accepted message can be written again");
    assert!(f.len() > 4);
    let len = u32::from_le_bytes([f[0], f[1], f[2], f[3]]) as usize;
    assert_eq!(len, f.len() - 4);
    assert!((1..=MAX_FRAME).contains(&len));
    let again = decode(&f[4..]).expect("a written message reads back");
    assert_eq!(again, m);
    let f2 = encode(&again).expect("a message read back can be written again");
    assert_eq!(&f2[..], &f[..]);
    if matches!(
        m,
        HostMsg::Open { .. } | HostMsg::Arm { .. } | HostMsg::Claim { .. }
    ) {
        assert!(format!("{m:?}").contains("Token(hidden)"));
    }
}

/// Whether `part` of a pipe name holds no backslash and no control
/// character.
fn plain(part: &str) -> bool {
    !part.contains('\\') && !part.chars().any(char::is_control)
}

/// `name` as the pipe of a claim: passes exactly when it is a local pipe
/// name (the prefix, then a non-empty plain rest) of at most
/// `MAX_PIPE_NAME` bytes, and a claim with it is usable exactly when the
/// name passes and neither process id is 0.
fn pipe_name(name: &str) {
    let ok = pipe_name_ok(name);
    let want = name.len() <= MAX_PIPE_NAME
        && name
            .strip_prefix(PIPE_PREFIX)
            .is_some_and(|rest| !rest.is_empty() && plain(rest));
    assert_eq!(ok, want, "{name:?}");
    if ok {
        // Only the prefix's backslashes: no other computer, no subfolder.
        assert_eq!(
            name.matches('\\').count(),
            PIPE_PREFIX.matches('\\').count()
        );
    }
    let claim = |host_pid: u32, child_pid: u32| HostClaim {
        host_pid,
        pipe: name.to_owned(),
        token: Token([0x5a; TOKEN_LEN]),
        child_pid,
    };
    assert_eq!(claim_ok(&claim(1, 2)), ok);
    assert!(!claim_ok(&claim(0, 2)));
    assert!(!claim_ok(&claim(1, 0)));
}

/// `text` split at NUL bytes into a folder name, an account identifier and
/// a random part: the control pipe name made of them passes the check
/// exactly when every part is plain and the name fits.
fn made_name(text: &str) {
    let mut parts = text.splitn(3, '\0');
    let dir = parts.next().unwrap_or("");
    let sid = parts.next().unwrap_or("");
    let random = parts.next().unwrap_or("");
    let name = control_pipe_name(dir, sid, random);
    assert!(name.starts_with(PIPE_PREFIX));
    let want = plain(dir) && plain(sid) && plain(random) && name.len() <= MAX_PIPE_NAME;
    assert_eq!(pipe_name_ok(&name), want, "{name:?}");
}

/// `data` repeated past the largest frame is refused for its size, and a
/// message too large for a frame is refused when written.
fn oversize(data: &[u8]) {
    let extra = usize::from(data.get(2).copied().unwrap_or(0));
    let want = MAX_FRAME + 1 + extra;
    let mut body = Vec::with_capacity(want);
    while body.len() < want {
        let take = (want - body.len()).min(data.len());
        body.extend_from_slice(&data[..take]);
    }
    assert_eq!(decode(&body), Err(HostWireError::Invalid("frame size")));
    let long = HostMsg::Failed("x".repeat(MAX_FRAME + extra));
    assert_eq!(encode(&long).map(|_| ()), Err(HostWireError::TooLarge));
}
