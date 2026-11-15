//! Paste filtering and bracketing (xterm ctlseqs "Bracketed Paste Mode";
//! spec vt-core sections 7 and 9).
//!
//! The pasted text is attacker-controlled (it may come from a web page). The
//! filter removes every C0 control except HT, CR and LF, plus DEL and every
//! C1 control (U+0080..U+009F). Without ESC and without C1 CSI (U+009B) no
//! control sequence can be formed, so the text cannot contain the end marker
//! `CSI 201 ~` and cannot leave the bracket, nor send line-editor controls
//! such as ^C, ^U or ^W.

use super::InputModes;
use super::write::is_control;

const START: &[u8] = b"\x1b[200~";
const END: &[u8] = b"\x1b[201~";

pub(crate) fn encode(text: &str, modes: &InputModes, out: &mut Vec<u8>) {
    if text.is_empty() {
        return;
    }
    if modes.bracketed_paste {
        // Even when filtering removes everything, the program sees the
        // (empty) paste it can account for.
        out.extend_from_slice(START);
        filter(text, false, out);
        out.extend_from_slice(END);
    } else {
        // Without 2004 a line end is a typed Enter: LF becomes CR, and CR LF
        // is one CR (ctlseqs mode 2006: "Normally when xterm writes
        // selections to the host, it translates newlines to carriage
        // returns").
        filter(text, true, out);
    }
}

/// Copies `text` in runs, skipping removed characters.
fn filter(text: &str, lf_to_cr: bool, out: &mut Vec<u8>) {
    let bytes = text.as_bytes();
    let mut run = 0;
    let mut prev_cr = false;
    for (i, c) in text.char_indices() {
        let keep_control = matches!(c, '\t' | '\r' | '\n');
        if (c == '\n' && lf_to_cr) || (is_control(c) && !keep_control) {
            if let Some(s) = bytes.get(run..i) {
                out.extend_from_slice(s);
            }
            run = i + c.len_utf8();
            if c == '\n' && !prev_cr {
                out.push(b'\r');
            }
        }
        prev_cr = c == '\r';
    }
    if let Some(s) = bytes.get(run..) {
        out.extend_from_slice(s);
    }
}
