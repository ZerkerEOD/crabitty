//! Device reports. Owned by WP-term-a. All replies go through
//! `TermState::reply` (capped, suppressed for mirrors) and use 7-bit
//! controls unless S8C1T is in force.

use super::TermState;

impl TermState {
    /// DECID (`ESC Z`): answered like DA1.
    pub(super) fn decid(&mut self) {}

    /// S7C1T (`ESC SP F`): replies use 7-bit controls.
    pub(super) fn s7c1t(&mut self) {}

    /// S8C1T (`ESC SP G`): replies use 8-bit C1 controls, UTF-8 encoded.
    pub(super) fn s8c1t(&mut self) {}
}

csi_stubs! {
    /// DA1 (`CSI c`): `CSI ? <Config.identity.da1> c`.
    da1,
    /// DA2 (`CSI > c`).
    da2,
    /// DA3 (`CSI = c`): `DCS ! | unit-id ST`.
    da3,
    /// DSR 5 (status) and 6 (CPR, honouring DECOM).
    dsr,
    /// DEC DSR (`CSI ? Ps n`): 6 DECXCPR, 15 printer, 25 UDK, 26 keyboard,
    /// 53/55/56 locator, 62 macro space, 63 memory checksum, 75 data
    /// integrity, 85 multi-session; unknown values get no reply.
    dsr_private,
    /// DECRQM for ANSI modes (`CSI Ps $ p`).
    decrqm_ansi,
    /// DECRQM for DEC private modes (`CSI ? Ps $ p`).
    decrqm_private,
    /// DECRQCRA (`CSI Pi;Pg;Pt;Pl;Pb;Pr * y`): only when
    /// `ReportPolicy::rectangle_checksum`; reply `DCS Pi ! ~ XXXX ST`.
    decrqcra,
    /// XTVERSION (`CSI > q`): only when `Identity::xtversion` is set.
    xtversion,
}
