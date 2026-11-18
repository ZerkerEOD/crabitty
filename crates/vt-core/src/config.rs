//! Engine configuration and every security limit (spec section 7).
//!
//! Terminal output is attacker-controlled. Every buffer, table and queue the
//! engine grows from output has a cap here, and every cap has a defined
//! overflow behaviour, documented on its field. No input may cause a panic or
//! an allocation that is not bounded by one of these numbers.
//!
//! [`Config::sanitized`] clamps every value into its hard range; the engine
//! calls it on construction, so an embedder cannot configure an unbounded
//! engine by mistake.

use crate::grid::{Rgb, Size};

/// Hard upper bound on columns. Protects against embedder bugs; output cannot
/// grow the grid beyond the size the embedder sets (DECCOLM only selects 80 or
/// 132).
pub const MAX_COLS: u16 = 4096;

/// Hard upper bound on rows.
pub const MAX_ROWS: u16 = 4096;

/// Maximum number of CSI and DCS parameters, counting sub-parameters. Excess
/// parameters are dropped and the sequence is still dispatched with
/// [`Csi::params_truncated`](crate::parser::Csi::params_truncated) set.
pub const MAX_PARAMS: usize = 32;

/// Maximum number of intermediate bytes in an escape, CSI or DCS sequence.
/// A sequence with more is consumed and ignored (not dispatched).
pub const MAX_INTERMEDIATES: usize = 2;

/// Parameter values saturate at this value (ECMA-48 sets no maximum; xterm
/// clamps similarly). Handlers clamp further to the grid.
pub const MAX_PARAM_VALUE: u16 = u16::MAX;

/// `Limits::scrollback_rows` value that sets no row limit: scrollback is
/// then bounded by `scrollback_max_bytes` alone.
pub const UNLIMITED_SCROLLBACK_ROWS: u32 = u32::MAX;

/// `Limits::scrollback_max_bytes` value that sets no memory limit:
/// scrollback is then bounded by `scrollback_rows` alone.
pub const UNLIMITED_SCROLLBACK_BYTES: u64 = u64::MAX;

/// Size limits. Every field has a default and, except the two scrollback
/// limits, a hard maximum.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Scrollback rows kept for the primary screen. Default 10 000; any
    /// value is honoured, and [`UNLIMITED_SCROLLBACK_ROWS`] sets no row
    /// limit. The oldest row is evicted when full. The alternate screen
    /// never has scrollback. Scrollback is never allocated ahead: it grows
    /// with the rows actually kept.
    pub scrollback_rows: u32,
    /// Byte cap for scrollback storage (cells plus per-row extras), checked
    /// together with `scrollback_rows`; whichever is reached first evicts.
    /// Default 128 MiB; any value is honoured, and
    /// [`UNLIMITED_SCROLLBACK_BYTES`] sets no byte limit. These two limits
    /// have no hard maximum because output cannot raise them: only the
    /// embedder sets them (from the user's own configuration).
    pub scrollback_max_bytes: u64,
    /// OSC payload cap in bytes (after the introducer, before the terminator).
    /// Default 1 MiB, which admits a 750 KiB OSC 52 clipboard write. On
    /// overflow the whole sequence is discarded up to its terminator and
    /// nothing is dispatched. Hard maximum 16 MiB.
    pub osc_max_bytes: usize,
    /// DCS payload cap for the string handlers that buffer (DECRQSS,
    /// XTGETTCAP). Default 4 KiB; on overflow the request is ignored.
    ///
    /// The parser enforces this cap too, which bounds its tail: once the
    /// data of one DCS exceeds it, the parser aborts the string
    /// (`dcs_unhook(true)`) and skips to the terminator. A handler that
    /// needs more (Sixel, later) gets its own cap.
    pub dcs_max_bytes: usize,
    /// APC, PM and SOS payload cap. Phase 1 consumes and ignores these
    /// strings; the cap bounds the parser tail. Default 64 KiB.
    pub apc_max_bytes: usize,
    /// Window and icon title cap in bytes of UTF-8. Longer titles are
    /// truncated at a character boundary. Default 4096.
    pub title_max_bytes: usize,
    /// Depth of the XTWINOPS 22/23 title stack. A push onto a full stack drops
    /// the oldest entry. Default 10.
    pub title_stack_depth: usize,
    /// Depth of each Kitty keyboard flag stack (one per screen). A push onto a
    /// full stack evicts the oldest entry, as the Kitty keyboard protocol
    /// specification requires. Default 16.
    pub kitty_keyboard_stack_depth: usize,
    /// OSC 8 URI cap in bytes. A longer URI is rejected: the text is printed
    /// without a link. Default 2048.
    pub hyperlink_uri_max_bytes: usize,
    /// OSC 8 `id=` parameter cap in bytes. A longer id is rejected like a long
    /// URI. Default 256.
    pub hyperlink_id_max_bytes: usize,
    /// Live hyperlinks per terminal. When full, unreferenced links are swept;
    /// if still full, new links are rejected (text printed without a link).
    /// Default 65 536.
    pub hyperlinks_max: u32,
    /// Code points per grapheme cluster, base included. Further extending code
    /// points are dropped. Default 32 (UAX #15 section 13, stream-safe text,
    /// allows 30 non-starters in a row).
    pub grapheme_max_codepoints: usize,
    /// Pending reply bytes not yet taken by the embedder. Replies that would
    /// exceed the cap are dropped whole (never cut mid-sequence) and counted
    /// in [`Stats`](crate::term::Stats). Default 64 KiB.
    pub replies_max_bytes: usize,
    /// Pending events not yet drained. On overflow, coalescible events (title,
    /// bell, mode changes) merge; others are dropped and counted. Default 1024.
    pub events_max: usize,
    /// Outstanding OSC 52 read requests awaiting the embedder. Further reads
    /// are refused (no reply). Default 4.
    pub clipboard_requests_max: usize,
    /// OSC 7 path cap in bytes after percent-decoding. Default 4096.
    pub cwd_max_bytes: usize,
    /// Desktop-notification title plus body cap in bytes (OSC 9, OSC 777).
    /// Default 4096; longer text is truncated at a character boundary.
    pub notification_max_bytes: usize,
    /// Inline images (Kitty graphics protocol; inline-images spec 9).
    pub images: ImageLimits,
}

/// Limits for inline images, per terminal (inline-images spec section 9).
/// Every overflow is answered with the documented error and never panics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageLimits {
    /// Bytes of one image's payload after base64, chunks assembled.
    /// Default 64 MiB, range 1 KiB to 256 MiB. Past it the rest of the
    /// transmission is skipped and answered `EFBIG`.
    pub max_payload_bytes: usize,
    /// Width or height in pixels. Default 16 384, range 1 to 32 768.
    pub max_dimension: u32,
    /// Width times height. Default 33 554 432 (an 8K frame), range 1 to
    /// 268 435 456.
    pub max_pixels: u64,
    /// Payloads held plus decoded pixels (4 bytes per pixel) for all
    /// images of this terminal. Default 256 MiB, range 1 MiB to 4 GiB.
    /// Older images are evicted to make room; an image that cannot fit is
    /// refused with `ENOSPC`.
    pub max_memory_bytes: u64,
    /// Stored images. Default 1024, range 1 to 65 536.
    pub max_images: u32,
    /// Placements on both screens. Default 4096, range 1 to 65 536; the
    /// oldest placement goes when a new one would exceed it.
    pub max_placements: u32,
}

impl Default for ImageLimits {
    fn default() -> Self {
        Self {
            max_payload_bytes: 64 << 20,
            max_dimension: 16_384,
            max_pixels: 1 << 25,
            max_memory_bytes: 256 << 20,
            max_images: 1024,
            max_placements: 4096,
        }
    }
}

impl ImageLimits {
    /// Clamps every field into its hard range.
    pub fn sanitized(mut self) -> Self {
        self.max_payload_bytes = self.max_payload_bytes.clamp(1 << 10, 256 << 20);
        self.max_dimension = self.max_dimension.clamp(1, 32_768);
        self.max_pixels = self.max_pixels.clamp(1, 1 << 28);
        self.max_memory_bytes = self.max_memory_bytes.clamp(1 << 20, 4 << 30);
        self.max_images = self.max_images.clamp(1, 65_536);
        self.max_placements = self.max_placements.clamp(1, 65_536);
        self
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            scrollback_rows: 10_000,
            scrollback_max_bytes: 128 << 20,
            osc_max_bytes: 1 << 20,
            dcs_max_bytes: 4096,
            apc_max_bytes: 64 << 10,
            title_max_bytes: 4096,
            title_stack_depth: 10,
            kitty_keyboard_stack_depth: 16,
            hyperlink_uri_max_bytes: 2048,
            hyperlink_id_max_bytes: 256,
            hyperlinks_max: 65_536,
            grapheme_max_codepoints: 32,
            replies_max_bytes: 64 << 10,
            events_max: 1024,
            clipboard_requests_max: 4,
            cwd_max_bytes: 4096,
            notification_max_bytes: 4096,
            images: ImageLimits::default(),
        }
    }
}

impl Limits {
    /// Clamps every field into its hard range. The scrollback limits have
    /// none and are kept as given.
    pub fn sanitized(mut self) -> Self {
        self.osc_max_bytes = self.osc_max_bytes.clamp(256, 16 << 20);
        self.dcs_max_bytes = self.dcs_max_bytes.clamp(64, 1 << 20);
        self.apc_max_bytes = self.apc_max_bytes.clamp(64, 16 << 20);
        self.title_max_bytes = self.title_max_bytes.clamp(16, 64 << 10);
        self.title_stack_depth = self.title_stack_depth.min(64);
        self.kitty_keyboard_stack_depth = self.kitty_keyboard_stack_depth.clamp(1, 256);
        self.hyperlink_uri_max_bytes = self.hyperlink_uri_max_bytes.clamp(16, 64 << 10);
        self.hyperlink_id_max_bytes = self.hyperlink_id_max_bytes.clamp(1, 4096);
        self.hyperlinks_max = self.hyperlinks_max.clamp(16, 1 << 22);
        self.grapheme_max_codepoints = self.grapheme_max_codepoints.clamp(2, 256);
        self.replies_max_bytes = self.replies_max_bytes.clamp(256, 16 << 20);
        self.events_max = self.events_max.clamp(16, 1 << 16);
        self.clipboard_requests_max = self.clipboard_requests_max.min(64);
        self.cwd_max_bytes = self.cwd_max_bytes.clamp(16, 64 << 10);
        self.notification_max_bytes = self.notification_max_bytes.clamp(16, 64 << 10);
        self.images = self.images.sanitized();
        self
    }
}

/// How C1 control code points (U+0080 to U+009F) are treated.
///
/// The parser decodes UTF-8 before the state machine, so a C1 control can only
/// arrive as a two-byte UTF-8 sequence (`C2 80` to `C2 9F`). A raw byte in
/// 0x80..=0x9F is invalid UTF-8 and becomes U+FFFD.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum C1Policy {
    /// Drop C1 code points: never executed, never printed. Default. A C1
    /// control inside a sequence is ignored as if absent.
    #[default]
    Ignore,
    /// Execute C1 code points as their 7-bit equivalents `ESC Fe`
    /// (ECMA-48 section 5.3), including CSI (U+009B), OSC (U+009D) and
    /// ST (U+009C) as a string terminator.
    Execute,
}

/// Whether the engine emits replies to the host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EngineRole {
    /// The engine owns the PTY: it answers device queries and its replies
    /// are written to the PTY. Default.
    #[default]
    Owner,
    /// A mirror of an engine elsewhere (an attached client of the session
    /// daemon). Replies are computed identically but discarded, because only
    /// the engine that owns the PTY answers (ADR 0112).
    Mirror,
}

/// What the engine does with an OSC 52 request of one kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClipboardAccess {
    /// Refuse silently: no event, no reply.
    Deny,
    /// Emit an event; the embedder decides (for reads: prompt the user and
    /// answer with [`Terminal::answer_clipboard_read`](crate::Terminal::answer_clipboard_read)).
    Ask,
    /// Emit an event the embedder may act on without asking. For reads the
    /// embedder must still answer; the engine never touches a clipboard.
    Allow,
}

/// OSC 52 policy. Write-only by default; reads require embedder approval
/// (spec 5.5, spec 7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClipboardPolicy {
    /// Writes (`OSC 52 ; Pc ; base64 ST`). Default [`ClipboardAccess::Allow`].
    pub write: ClipboardAccess,
    /// Reads (`OSC 52 ; Pc ; ? ST`). Default [`ClipboardAccess::Ask`].
    pub read: ClipboardAccess,
}

impl Default for ClipboardPolicy {
    fn default() -> Self {
        Self {
            write: ClipboardAccess::Allow,
            read: ClipboardAccess::Ask,
        }
    }
}

/// Which queries that disclose information the engine answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[allow(clippy::struct_excessive_bools)]
pub struct ReportPolicy {
    /// DECRQCRA rectangle checksum (`CSI Pi;Pg;Pt;Pl;Pb;Pr * y`). It lets a
    /// program read screen content it did not write, so it is off by
    /// default; the conformance rig turns it on (esctest2 needs it).
    pub rectangle_checksum: bool,
    /// XTWINOPS 20 and 21 (report icon label and window title). Off by
    /// default: echoing a title back into the input stream is a known
    /// injection vector.
    pub title_report: bool,
    /// OSC 4, 10, 11, 12 colour queries (`?`). On by default; programs use
    /// them to choose light or dark themes.
    pub color_query: bool,
    /// XTWINOPS size reports (14, 16, 18, 19). On by default.
    pub size_report: bool,
}

impl Default for ReportPolicy {
    fn default() -> Self {
        Self {
            rectangle_checksum: false,
            title_report: false,
            color_query: true,
            size_report: true,
        }
    }
}

/// Default colours supplied by the embedder (the theme). OSC 4, 10, 11 and 12
/// override them per terminal; OSC 104 and 110 to 112 restore these values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultColors {
    /// The 256-entry palette.
    pub palette: [Rgb; 256],
    /// Default foreground.
    pub foreground: Rgb,
    /// Default background.
    pub background: Rgb,
    /// Cursor colour; `None` means "use the foreground of the cell".
    pub cursor: Option<Rgb>,
}

impl Default for DefaultColors {
    fn default() -> Self {
        Self {
            palette: crate::grid::xterm_palette(),
            foreground: Rgb::new(0xe5, 0xe5, 0xe5),
            background: Rgb::new(0, 0, 0),
            cursor: None,
        }
    }
}

/// Identification strings for device-attribute replies. The product name is
/// supplied by the embedder from the brand crate; this crate never names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// Primary DA reply parameters after `CSI ?` and before `c`. Default
    /// `65;1;6;22;28`:
    /// - `65`, the service class of the VT510 to VT525 (xterm ctlseqs,
    ///   Primary DA), matching the power-on conformance level (DECSCL 65).
    ///   The VT510 manual (DA1) has the VT510 itself answer class 64, as a
    ///   level-4 terminal; ctlseqs gives 65 for the VT5xx family.
    /// - Only attributes vt-core implements, numbered as in ctlseqs and the
    ///   VT510 DA1 table: `1` 132 columns (DECCOLM, mode 40), `6` selective
    ///   erase (DECSCA, DECSED, DECSEL, DECSERA), `22` ANSI colour (SGR
    ///   colours; ctlseqs "ANSI color, e.g., VT525"), `28` rectangular
    ///   editing (DECCRA, DECFRA, DECERA, DECCARA, DECRARA).
    ///
    /// Not claimed because vt-core lacks them: 2 printer, 3 ReGIS, 4 Sixel,
    /// 7 soft fonts, 8 UDKs, 9 NRCS, 15 technical characters (designating
    /// `>` is accepted but not mapped), 16/29 locator, 17 terminal state
    /// interrogation, 18 user windows. 21 (horizontal scrolling) is left out
    /// because neither source says which functions it stands for.
    pub da1: String,
    /// Secondary DA reply parameters after `CSI >` and before `c`. Default
    /// `61;<CONFORMANCE_REV>;0`:
    /// - `Pp` 61, the VT510's identification code (VT510 manual, DA2;
    ///   ctlseqs Secondary DA "61 => VT510"), consistent with class 65 in
    ///   DA1. Programs that derive the VT level from `Pp` (esctest2's DECDSR
    ///   tests: above 24 means VT400 or later) then expect the level-4
    ///   report forms vt-core sends (DECXCPR with a page, the 4-parameter
    ///   keyboard DSR).
    /// - `Pv` the firmware version: here [`CONFORMANCE_REV`](crate::CONFORMANCE_REV),
    ///   the engine's behaviour revision (the VT510 used 10 for V1.0 and 20
    ///   for V2.0).
    /// - `Pc` 0: "STD keyboard" in the VT510 manual, the ROM cartridge
    ///   number "always zero" in ctlseqs.
    pub da2: String,
    /// Tertiary DA unit id: eight hex digits in `DCS ! | id ST`.
    pub da3_unit_id: String,
    /// XTVERSION reply text in `DCS > | text ST`, for example `"name(1.2.3)"`.
    /// Empty means do not answer XTVERSION.
    pub xtversion: String,
    /// XTGETTCAP `TN` (terminal name). Empty means not answered.
    pub terminal_name: String,
}

impl Default for Identity {
    fn default() -> Self {
        Self {
            da1: "65;1;6;22;28".into(),
            da2: format!("61;{};0", crate::CONFORMANCE_REV),
            da3_unit_id: "00000000".into(),
            xtversion: String::new(),
            terminal_name: String::new(),
        }
    }
}

/// Engine configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct Config {
    /// Initial size. Each dimension is clamped to `1..=MAX_COLS` / `1..=MAX_ROWS`.
    pub size: Size,
    /// Size limits.
    pub limits: Limits,
    /// C1 control handling.
    pub c1: C1Policy,
    /// Whether replies are emitted.
    pub role: EngineRole,
    /// OSC 52 policy.
    pub clipboard: ClipboardPolicy,
    /// Information-disclosing query policy.
    pub reports: ReportPolicy,
    /// OSC 8 URI schemes accepted, lower case, without `:`. A link with any
    /// other scheme is not attached. Default `["http", "https", "mailto",
    /// "file"]` (spec 7: sanitise link schemes).
    pub hyperlink_schemes: Vec<String>,
    /// Treat East Asian Ambiguous characters (UAX #11) as wide. Default false.
    /// Part of the saved state, because it changes widths.
    pub ambiguous_wide: bool,
    /// Theme colours.
    pub colors: DefaultColors,
    /// Device-attribute identity.
    pub identity: Identity,
    /// Cell size in pixels, for XTWINOPS 14/16 and SGR-pixel mouse reports.
    /// `(0, 0)` means unknown; size reports then answer zeros.
    pub cell_pixels: (u16, u16),
    /// Alt (Meta) sends `ESC` before the key in legacy encoding (xterm
    /// `metaSendsEscape`). Default true.
    pub alt_sends_escape: bool,
    /// Backspace sends DEL (0x7F) when DECBKM (mode 67) is reset, BS when set
    /// (DEC STD 070). Default true: the mode starts reset.
    pub backspace_sends_del: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            size: Size::new(80, 24),
            limits: Limits::default(),
            c1: C1Policy::default(),
            role: EngineRole::default(),
            clipboard: ClipboardPolicy::default(),
            reports: ReportPolicy::default(),
            hyperlink_schemes: ["http", "https", "mailto", "file"]
                .into_iter()
                .map(String::from)
                .collect(),
            ambiguous_wide: false,
            colors: DefaultColors::default(),
            identity: Identity::default(),
            cell_pixels: (0, 0),
            alt_sends_escape: true,
            backspace_sends_del: true,
        }
    }
}

impl Config {
    /// Clamps the size and every limit into its hard range and lower-cases
    /// the scheme list.
    pub fn sanitized(mut self) -> Self {
        self.size = clamp_size(self.size);
        self.limits = self.limits.sanitized();
        for s in &mut self.hyperlink_schemes {
            s.make_ascii_lowercase();
        }
        self
    }
}

/// The engine parameters that affect state, which a mirror must share with
/// the engine it mirrors (remote-sessions spec 6.5, snapshot section 0x06).
/// Policies that only affect replies, clipboard access or colours are not
/// here: they stay each side's own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineParams {
    /// Every limit, including the image memory budget that decides
    /// evictions.
    pub limits: Limits,
    /// C1 handling.
    pub c1: C1Policy,
    /// OSC 8 schemes accepted (lowercase).
    pub hyperlink_schemes: Vec<String>,
    /// Cell size in pixels (image placement footprints).
    pub cell_pixels: (u16, u16),
}

impl Config {
    /// This configuration with a mirrored engine's state-affecting
    /// parameters adopted, sanitised by this build's hard ranges. The flag
    /// is `true` when every parameter was adopted unchanged; `false` means
    /// [`Config::sanitized`] changed one, and the mirror cannot reproduce
    /// the engine byte for byte (the client then asks for screen mode,
    /// remote-sessions 6.5).
    #[must_use]
    pub fn with_engine_params(mut self, p: &EngineParams) -> (Self, bool) {
        self.limits = p.limits.clone();
        self.c1 = p.c1;
        self.hyperlink_schemes = p.hyperlink_schemes.clone();
        self.cell_pixels = p.cell_pixels;
        let config = self.sanitized();
        let unchanged = config.limits == p.limits
            && config.c1 == p.c1
            && config.hyperlink_schemes == p.hyperlink_schemes
            && config.cell_pixels == p.cell_pixels;
        (config, unchanged)
    }

    /// The state-affecting parameters of this configuration.
    #[must_use]
    pub fn engine_params(&self) -> EngineParams {
        EngineParams {
            limits: self.limits.clone(),
            c1: self.c1,
            hyperlink_schemes: self.hyperlink_schemes.clone(),
            cell_pixels: self.cell_pixels,
        }
    }
}

/// Clamps a size to `1..=MAX_COLS` by `1..=MAX_ROWS`.
pub fn clamp_size(size: Size) -> Size {
    Size::new(size.cols.clamp(1, MAX_COLS), size.rows.clamp(1, MAX_ROWS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitized_clamps_hostile_values() {
        let mut c = Config {
            size: Size::new(0, 60_000),
            ..Config::default()
        };
        c.limits.osc_max_bytes = usize::MAX;
        c.limits.scrollback_rows = 5_000_000;
        c.limits.scrollback_max_bytes = UNLIMITED_SCROLLBACK_BYTES;
        c.hyperlink_schemes = vec!["HTTPS".into()];
        let c = c.sanitized();
        assert_eq!(c.size, Size::new(1, MAX_ROWS));
        assert_eq!(c.limits.osc_max_bytes, 16 << 20);
        // The scrollback limits are the user's own and are kept.
        assert_eq!(c.limits.scrollback_rows, 5_000_000);
        assert_eq!(c.limits.scrollback_max_bytes, UNLIMITED_SCROLLBACK_BYTES);
        assert_eq!(c.hyperlink_schemes, ["https"]);
    }

    #[test]
    fn engine_params_round_trip_and_report_clamping() {
        let mut daemon = Config::default();
        daemon.limits.images.max_memory_bytes = 64 << 20;
        daemon.c1 = C1Policy::Execute;
        daemon.cell_pixels = (9, 18);
        let p = daemon.clone().sanitized().engine_params();
        let (mirror, unchanged) = Config {
            role: EngineRole::Mirror,
            ..Config::default()
        }
        .with_engine_params(&p);
        assert!(unchanged);
        assert_eq!(mirror.engine_params(), p);
        assert_eq!(mirror.role, EngineRole::Mirror);

        // A parameter beyond this build's hard range is clamped and reported.
        let mut hostile = p.clone();
        hostile.limits.osc_max_bytes = usize::MAX;
        let (clamped, unchanged) = Config::default().with_engine_params(&hostile);
        assert!(!unchanged);
        assert_eq!(clamped.limits.osc_max_bytes, 16 << 20);

        // Upper-case schemes are lowered by `sanitized`, so they are not
        // adopted unchanged.
        let mut upper = p;
        upper.hyperlink_schemes = vec!["HTTPS".into()];
        assert!(!Config::default().with_engine_params(&upper).1);
    }

    #[test]
    fn defaults_are_already_sane() {
        assert_eq!(Config::default().sanitized(), Config::default());
    }
}
