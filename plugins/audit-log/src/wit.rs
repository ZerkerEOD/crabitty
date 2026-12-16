//! The WIT types this plugin exchanges over the service RPC
//! (`crates/plugin-api/wit/`; encoding `crates/plugin-rpc/WIRE.md` section
//! 5). The RPC crate carries only the Phase 4 broker types, so the
//! `events`, `ui`, `secrets`, `settings`, `files`, `timers` and `log`
//! shapes are written here, field and case order exactly as in the WIT.
//!
//! **Assumption** (WIRE.md 5.2 does not list `flags`): a `flags` type of at
//! most 8 members is one byte, bit *i* for member *i* in declaration order,
//! as the component model's canonical ABI lays it out and as the host's
//! event queue numbers the kinds (`plugin-host` `events::bit`).

use crabitty_plugin_rpc::value::{Reader, Value, ValueError, Writer};

/// `events.kinds` bits.
pub mod kinds {
    /// `panes`.
    pub const PANES: u8 = 1;
    /// `pane-state`.
    pub const PANE_STATE: u8 = 2;
    /// `commands`.
    pub const COMMANDS: u8 = 4;
    /// `output`.
    pub const OUTPUT: u8 = 8;
    /// `bell`.
    pub const BELL: u8 = 16;
    /// `settings`.
    pub const SETTINGS: u8 = 32;
    /// `appearance`.
    pub const APPEARANCE: u8 = 64;
    /// `recording`.
    pub const RECORDING: u8 = 128;

    /// Names of the set bits.
    pub fn names(bits: u8) -> Vec<String> {
        const N: [&str; 8] = [
            "panes",
            "pane-state",
            "commands",
            "output",
            "bell",
            "settings",
            "appearance",
            "recording",
        ];
        (0..8)
            .filter(|i| bits & (1 << i) != 0)
            .map(|i| N[i].to_owned())
            .collect()
    }
}

fn u16_of(r: &mut Reader<'_>) -> Result<u16, ValueError> {
    r.u16()
}

/// `terminal.pane-info`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneInfo {
    /// `id`.
    pub id: u64,
    /// `tab`.
    pub tab: u64,
    /// `window`.
    pub window: u64,
    /// `title`.
    pub title: String,
    /// `cwd`.
    pub cwd: Option<String>,
    /// `foreground`.
    pub foreground: Option<String>,
    /// `profile`.
    pub profile: Option<String>,
    /// `rows`.
    pub rows: u16,
    /// `cols`.
    pub cols: u16,
    /// `focused`.
    pub focused: bool,
    /// `integrated`.
    pub integrated: bool,
    /// `opened-by-caller`.
    pub opened_by_caller: bool,
}

impl Value for PaneInfo {
    fn encode(&self, w: &mut Vec<u8>) {
        self.id.encode(w);
        self.tab.encode(w);
        self.window.encode(w);
        self.title.encode(w);
        self.cwd.encode(w);
        self.foreground.encode(w);
        self.profile.encode(w);
        w.uleb(u64::from(self.rows));
        w.uleb(u64::from(self.cols));
        w.bool(self.focused);
        w.bool(self.integrated);
        w.bool(self.opened_by_caller);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            id: r.u64()?,
            tab: r.u64()?,
            window: r.u64()?,
            title: r.string()?,
            cwd: Option::decode(r)?,
            foreground: Option::decode(r)?,
            profile: Option::decode(r)?,
            rows: u16_of(r)?,
            cols: u16_of(r)?,
            focused: r.bool()?,
            integrated: r.bool()?,
            opened_by_caller: r.bool()?,
        })
    }
}

/// `events.command`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Command {
    /// `pane`.
    pub pane: u64,
    /// `tab`.
    pub tab: u64,
    /// `window`.
    pub window: u64,
    /// `command-line`.
    pub command_line: Option<String>,
    /// `cwd`.
    pub cwd: Option<String>,
    /// `exit-code`.
    pub exit_code: Option<i32>,
    /// `started`.
    pub started: Option<u64>,
    /// `finished`.
    pub finished: u64,
    /// `duration-ms`.
    pub duration_ms: Option<u64>,
}

impl Value for Command {
    fn encode(&self, w: &mut Vec<u8>) {
        self.pane.encode(w);
        self.tab.encode(w);
        self.window.encode(w);
        self.command_line.encode(w);
        self.cwd.encode(w);
        self.exit_code.encode(w);
        self.started.encode(w);
        self.finished.encode(w);
        self.duration_ms.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(Self {
            pane: r.u64()?,
            tab: r.u64()?,
            window: r.u64()?,
            command_line: Option::decode(r)?,
            cwd: Option::decode(r)?,
            exit_code: Option::decode(r)?,
            started: Option::decode(r)?,
            finished: r.u64()?,
            duration_ms: Option::decode(r)?,
        })
    }
}

/// `events.event`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// 0.
    PaneOpened(PaneInfo),
    /// 1.
    PaneClosed(u64),
    /// 2.
    PaneFocused(u64),
    /// 3.
    TitleChanged(u64, String),
    /// 4.
    CwdChanged(u64, String),
    /// 5.
    CommandFinished(Command),
    /// 6: (pane, lines).
    Output(u64, Vec<String>),
    /// 7.
    Bell(u64),
    /// 8.
    SettingsChanged,
    /// 9.
    AppearanceChanged(bool),
    /// 10: (kinds, count).
    Lost(u8, u64),
    /// 11: (pane, offset-ms, data).
    Recorded(u64, u64, Vec<u8>),
    /// 12: (pane, rows, cols, on).
    RecordingChanged(u64, u16, u16, bool),
}

impl Value for Event {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::PaneOpened(p) => {
                w.uleb(0);
                p.encode(w);
            }
            Self::PaneClosed(p) => {
                w.uleb(1);
                p.encode(w);
            }
            Self::PaneFocused(p) => {
                w.uleb(2);
                p.encode(w);
            }
            Self::TitleChanged(p, s) => {
                w.uleb(3);
                p.encode(w);
                s.encode(w);
            }
            Self::CwdChanged(p, s) => {
                w.uleb(4);
                p.encode(w);
                s.encode(w);
            }
            Self::CommandFinished(c) => {
                w.uleb(5);
                c.encode(w);
            }
            Self::Output(p, l) => {
                w.uleb(6);
                p.encode(w);
                l.encode(w);
            }
            Self::Bell(p) => {
                w.uleb(7);
                p.encode(w);
            }
            Self::SettingsChanged => w.uleb(8),
            Self::AppearanceChanged(b) => {
                w.uleb(9);
                w.bool(*b);
            }
            Self::Lost(k, n) => {
                w.uleb(10);
                w.byte(*k);
                n.encode(w);
            }
            Self::Recorded(p, o, d) => {
                w.uleb(11);
                p.encode(w);
                o.encode(w);
                w.bytes(d);
            }
            Self::RecordingChanged(p, rows, cols, on) => {
                w.uleb(12);
                p.encode(w);
                w.uleb(u64::from(*rows));
                w.uleb(u64::from(*cols));
                w.bool(*on);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(13)? {
            0 => Self::PaneOpened(PaneInfo::decode(r)?),
            1 => Self::PaneClosed(r.u64()?),
            2 => Self::PaneFocused(r.u64()?),
            3 => Self::TitleChanged(r.u64()?, r.string()?),
            4 => Self::CwdChanged(r.u64()?, r.string()?),
            5 => Self::CommandFinished(Command::decode(r)?),
            6 => Self::Output(r.u64()?, Vec::decode(r)?),
            7 => Self::Bell(r.u64()?),
            8 => Self::SettingsChanged,
            9 => Self::AppearanceChanged(r.bool()?),
            10 => Self::Lost(r.byte()?, r.u64()?),
            11 => Self::Recorded(r.u64()?, r.u64()?, r.bytes()?),
            _ => Self::RecordingChanged(r.u64()?, u16_of(r)?, u16_of(r)?, r.bool()?),
        })
    }
}

/// `ui.ui-event`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiEvent {
    /// 0.
    Confirmed(u64, bool),
    /// 1.
    Text(u64, String),
    /// 2.
    Picked(u64, String),
    /// 3.
    Cancelled(u64),
    /// 4: (panel, button).
    Button(String, String),
    /// 5: (panel, row, action).
    Row(String, String, String),
    /// 6: (panel, button, values).
    Submitted(String, String, Vec<(String, String)>),
    /// 7.
    PanelClosed(String),
    /// 8: (prompt, file handle).
    FileChosen(u64, u64),
}

impl Value for UiEvent {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Confirmed(p, b) => {
                w.uleb(0);
                p.encode(w);
                w.bool(*b);
            }
            Self::Text(p, s) => {
                w.uleb(1);
                p.encode(w);
                s.encode(w);
            }
            Self::Picked(p, s) => {
                w.uleb(2);
                p.encode(w);
                s.encode(w);
            }
            Self::Cancelled(p) => {
                w.uleb(3);
                p.encode(w);
            }
            Self::Button(a, b) => {
                w.uleb(4);
                a.encode(w);
                b.encode(w);
            }
            Self::Row(a, b, c) => {
                w.uleb(5);
                a.encode(w);
                b.encode(w);
                c.encode(w);
            }
            Self::Submitted(a, b, v) => {
                w.uleb(6);
                a.encode(w);
                b.encode(w);
                w.len(v.len());
                for (k, x) in v {
                    k.encode(w);
                    x.encode(w);
                }
            }
            Self::PanelClosed(p) => {
                w.uleb(7);
                p.encode(w);
            }
            Self::FileChosen(p, h) => {
                w.uleb(8);
                p.encode(w);
                h.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(9)? {
            0 => Self::Confirmed(r.u64()?, r.bool()?),
            1 => Self::Text(r.u64()?, r.string()?),
            2 => Self::Picked(r.u64()?, r.string()?),
            3 => Self::Cancelled(r.u64()?),
            4 => Self::Button(r.string()?, r.string()?),
            5 => Self::Row(r.string()?, r.string()?, r.string()?),
            6 => {
                let a = r.string()?;
                let b = r.string()?;
                let n = r.len(2)?;
                let mut v = Vec::with_capacity(n.min(256));
                for _ in 0..n {
                    v.push((r.string()?, r.string()?));
                }
                Self::Submitted(a, b, v)
            }
            7 => Self::PanelClosed(r.string()?),
            _ => Self::FileChosen(r.u64()?, r.u64()?),
        })
    }
}

/// `ui.tone`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// 0.
    Normal,
    /// 1.
    Accent,
    /// 2.
    Warning,
    /// 3.
    Error,
}

fn tone(w: &mut Vec<u8>, t: Tone) {
    w.uleb(t as u64);
}

/// `ui.status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// `text`.
    pub text: String,
    /// `tooltip`.
    pub tooltip: Option<String>,
    /// `action`.
    pub action: Option<String>,
    /// `tone`.
    pub tone: Tone,
}

impl Status {
    /// Encoded.
    pub fn encode(&self, w: &mut Vec<u8>) {
        self.text.encode(w);
        self.tooltip.encode(w);
        self.action.encode(w);
        tone(w, self.tone);
    }
}

/// `ui.button`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
    /// `id`.
    pub id: String,
    /// `label`.
    pub label: String,
    /// `tone`.
    pub tone: Tone,
}

impl Button {
    /// A normal button.
    pub fn new(id: &str, label: &str) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            tone: Tone::Normal,
        }
    }
    fn encode(&self, w: &mut Vec<u8>) {
        self.id.encode(w);
        self.label.encode(w);
        tone(w, self.tone);
    }
}

fn buttons(w: &mut Vec<u8>, b: &[Button]) {
    w.len(b.len());
    for x in b {
        x.encode(w);
    }
}

/// `ui.list-row`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListRow {
    /// `id`.
    pub id: String,
    /// `title`.
    pub title: String,
    /// `detail`.
    pub detail: Option<String>,
    /// `group`.
    pub group: Option<String>,
    /// `badges`.
    pub badges: Vec<String>,
    /// `tone`.
    pub tone: Tone,
}

/// `ui.field-kind`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldKind {
    /// 0: text (secret).
    Text(bool),
    /// 1.
    Multiline,
    /// 2.
    Toggle,
    /// 3.
    Integer(i64, i64),
    /// 4.
    Choice(Vec<(String, String)>),
}

/// `ui.field`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    /// `id`.
    pub id: String,
    /// `label`.
    pub label: String,
    /// `help`.
    pub help: Option<String>,
    /// `kind`.
    pub kind: FieldKind,
    /// `value`.
    pub value: String,
    /// `error`.
    pub error: Option<String>,
}

/// Arguments of `ui.show-list-panel`.
pub fn show_list_panel(
    panel: &str,
    title: &str,
    rows: &[ListRow],
    row_actions: &[Button],
    btns: &[Button],
) -> Vec<u8> {
    let mut w = Vec::new();
    panel.to_owned().encode(&mut w);
    None::<u64>.encode(&mut w);
    title.to_owned().encode(&mut w);
    Writer::len(&mut w, rows.len());
    for r in rows {
        r.id.encode(&mut w);
        r.title.encode(&mut w);
        r.detail.encode(&mut w);
        r.group.encode(&mut w);
        r.badges.encode(&mut w);
        tone(&mut w, r.tone);
    }
    buttons(&mut w, row_actions);
    buttons(&mut w, btns);
    w
}

/// Arguments of `ui.show-text-panel`.
pub fn show_text_panel(panel: &str, title: &str, text: &str, btns: &[Button]) -> Vec<u8> {
    let mut w = Vec::new();
    panel.to_owned().encode(&mut w);
    None::<u64>.encode(&mut w);
    title.to_owned().encode(&mut w);
    text.to_owned().encode(&mut w);
    buttons(&mut w, btns);
    w
}

/// Arguments of `ui.show-form-panel`.
pub fn show_form_panel(panel: &str, title: &str, fields: &[Field], btns: &[Button]) -> Vec<u8> {
    let mut w = Vec::new();
    panel.to_owned().encode(&mut w);
    None::<u64>.encode(&mut w);
    title.to_owned().encode(&mut w);
    Writer::len(&mut w, fields.len());
    for f in fields {
        f.id.encode(&mut w);
        f.label.encode(&mut w);
        f.help.encode(&mut w);
        match &f.kind {
            FieldKind::Text(secret) => {
                w.uleb(0);
                w.bool(*secret);
            }
            FieldKind::Multiline => w.uleb(1),
            FieldKind::Toggle => w.uleb(2),
            FieldKind::Integer(a, b) => {
                w.uleb(3);
                a.encode(&mut w);
                b.encode(&mut w);
            }
            FieldKind::Choice(c) => {
                w.uleb(4);
                Writer::len(&mut w, c.len());
                for (v, l) in c {
                    v.encode(&mut w);
                    l.encode(&mut w);
                }
            }
        }
        f.value.encode(&mut w);
        f.error.encode(&mut w);
    }
    buttons(&mut w, btns);
    w
}

/// Arguments of `ui.set-status` (every window).
pub fn set_status(item: &str, status: Option<&Status>) -> Vec<u8> {
    let mut w = Vec::new();
    item.to_owned().encode(&mut w);
    None::<u64>.encode(&mut w);
    match status {
        None => w.byte(0),
        Some(s) => {
            w.byte(1);
            s.encode(&mut w);
        }
    }
    w
}

/// The icons a status item may name (API 1.7, `ui2.status-icon`): the
/// RPC crate's shape.
pub use crabitty_plugin_rpc::status::StatusIcon;

/// The name of `ui2.set-status-icon` (API 1.7).
pub const STATUS_ICON_CALL: &str = crabitty_plugin_rpc::status::names::SET_STATUS_ICON;

/// Arguments of `ui2.set-status-icon` (every window): the icon and the
/// short text beside it.
pub fn set_status_icon(item: &str, icon: Option<StatusIcon>, short: Option<&str>) -> Vec<u8> {
    let args: crabitty_plugin_rpc::status::SetStatusIconArgs =
        (item.to_owned(), None, icon, short.map(str::to_owned));
    args.to_bytes()
}

/// Arguments of `ui.choose-file` in save mode.
pub fn choose_file_save(title: &str, suggested: &str) -> Vec<u8> {
    let mut w = Vec::new();
    w.uleb(1); // file-dialog-mode.save
    title.to_owned().encode(&mut w);
    Some(suggested.to_owned()).encode(&mut w);
    w
}

/// Arguments of `ui.notify`.
pub fn notify(title: &str, body: &str) -> Vec<u8> {
    let mut w = Vec::new();
    title.to_owned().encode(&mut w);
    body.to_owned().encode(&mut w);
    w.uleb(1); // urgency.normal
    w
}

/// Arguments of `log.write`.
pub fn log_write(level: u8, message: &str) -> Vec<u8> {
    let mut w = Vec::new();
    w.uleb(u64::from(level));
    message.to_owned().encode(&mut w);
    w
}

/// Arguments of `events.subscribe` (every pane).
pub fn subscribe(bits: u8) -> Vec<u8> {
    let mut w = vec![bits];
    None::<Vec<u64>>.encode(&mut w);
    w
}

/// Arguments of `timers.start`.
pub fn timer_start(delay_ms: u32, repeat: bool) -> Vec<u8> {
    let mut w = Vec::new();
    delay_ms.encode(&mut w);
    w.bool(repeat);
    w
}

/// Arguments of `files.write`.
pub fn files_write(handle: u64, contents: &[u8]) -> Vec<u8> {
    let mut w = Vec::new();
    handle.encode(&mut w);
    w.bytes(contents);
    w
}

/// Arguments of `terminal.pane`.
pub fn terminal_pane(id: u64) -> Vec<u8> {
    id.to_bytes()
}

/// A `list<key-value>` (the result of `settings.get-all`).
pub fn decode_key_values(r: &mut Reader<'_>) -> Result<Vec<(String, String)>, ValueError> {
    let n = r.len(2)?;
    let mut v = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        v.push((r.string()?, r.string()?));
    }
    Ok(v)
}

/// Encodes a `list<key-value>` (tests: a fake host's `settings.get-all`).
pub fn encode_key_values(kv: &[(String, String)], w: &mut Vec<u8>) {
    w.len(kv.len());
    for (k, v) in kv {
        k.encode(w);
        v.encode(w);
    }
}

/// Encodes an event batch (`guest.on-events` arguments).
pub fn encode_batch(batch: &[Event]) -> Vec<u8> {
    batch.to_vec().to_bytes()
}

/// Longest text of a `pane-via` looked at before it is cleaned (the host
/// bounds every field far below this; a longer one is cut first, so
/// cleaning stays cheap whatever arrives).
pub const MAX_VIA_TEXT: usize = 1024;

/// One `capture2-guest.on-pane-via` entry (API 1.6) as a `remote`
/// record's facts: `(run, pane, facts)`. The host is trusted, but what it
/// sends is still cleaned and bounded here: `None` when the run is not a
/// run id, or the alias, the marks, the source or a given `env` is not one
/// a `remote` record may hold. Such an entry is dropped, never written.
pub fn pane_via(
    v: &crabitty_plugin_rpc::hosts::PaneVia,
) -> Option<(String, u64, crate::record::body2::Via)> {
    if !crate::runinfo::is_run_id(&v.run) {
        return None;
    }
    let cut = |s: &str| crate::record::clip(s, MAX_VIA_TEXT);
    let opt = |s: &Option<String>| s.as_deref().map(cut);
    let env = opt(&v.env);
    let target = opt(&v.target);
    let jump = opt(&v.jump);
    let group = opt(&v.group);
    let via = crate::record::body2::Via::new(
        &cut(&v.alias),
        env.as_deref(),
        target.as_deref(),
        jump.as_deref(),
        group.as_deref(),
        &cut(&v.marks),
        &cut(&v.source),
    )?;
    Some((v.run.clone(), v.pane, via))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_round_trip() {
        let batch = vec![
            Event::PaneOpened(PaneInfo {
                id: 1,
                rows: 24,
                cols: 80,
                profile: Some("bash".into()),
                ..Default::default()
            }),
            Event::PaneClosed(1),
            Event::PaneFocused(2),
            Event::TitleChanged(1, "t".into()),
            Event::CwdChanged(1, "/x".into()),
            Event::CommandFinished(Command {
                pane: 1,
                exit_code: Some(-2),
                finished: 9,
                ..Default::default()
            }),
            Event::Output(1, vec!["a".into()]),
            Event::Bell(1),
            Event::SettingsChanged,
            Event::AppearanceChanged(true),
            Event::Lost(kinds::COMMANDS | kinds::RECORDING, 7),
            Event::Recorded(1, 5, b"hi".to_vec()),
            Event::RecordingChanged(1, 24, 80, true),
        ];
        let b = encode_batch(&batch);
        assert_eq!(Vec::<Event>::from_bytes(&b), Ok(batch));
        assert!(Event::from_bytes(&[13]).is_err());
        let ui = vec![
            UiEvent::Confirmed(1, true),
            UiEvent::Text(1, "x".into()),
            UiEvent::Picked(1, "x".into()),
            UiEvent::Cancelled(1),
            UiEvent::Button("p".into(), "b".into()),
            UiEvent::Row("p".into(), "r".into(), "a".into()),
            UiEvent::Submitted("p".into(), "b".into(), vec![("k".into(), "v".into())]),
            UiEvent::PanelClosed("p".into()),
            UiEvent::FileChosen(1, 2),
        ];
        for u in ui {
            assert_eq!(UiEvent::from_bytes(&u.to_bytes()), Ok(u));
        }
        assert_eq!(
            kinds::names(kinds::COMMANDS | kinds::RECORDING),
            vec!["commands", "recording"]
        );
    }

    fn via(alias: &str) -> crabitty_plugin_rpc::hosts::PaneVia {
        crabitty_plugin_rpc::hosts::PaneVia {
            run: "00000000000000aa".into(),
            pane: 7,
            alias: alias.into(),
            env: Some("wsl:Ubuntu".into()),
            target: Some("alice@web1.example:22".into()),
            jump: None,
            group: Some("clients".into()),
            marks: "injected".into(),
            source: "io.zerkersec.ssh-manager".into(),
        }
    }

    // Broken, this would show a `pane-via` entry with a bad alias, run,
    // marks, source or env kept (and later written as a record no reader
    // decodes), or control characters and over-long text kept in the
    // facts.
    #[test]
    fn a_pane_via_is_cleaned_and_a_bad_one_dropped() {
        let (run, pane, v) = pane_via(&via("web1")).expect("valid facts");
        assert_eq!((run.as_str(), pane), ("00000000000000aa", 7));
        assert_eq!(v.alias, "web1");
        assert_eq!(v.env.as_deref(), Some("wsl:Ubuntu"));
        assert_eq!(v.group.as_deref(), Some("clients"));
        assert_eq!(v.marks, "injected");

        let mut x = via("web1");
        x.target = Some(format!(
            "alice@\u{1b}[2Jweb1\u{202e}:22{}",
            "x".repeat(5000)
        ));
        x.group = Some("g\u{7}roup".into());
        let (_, _, v) = pane_via(&x).expect("cleaned, not dropped");
        let t = v.target.unwrap();
        assert!(t.len() <= crate::record::body2::MAX_TARGET, "{}", t.len());
        assert!(t.starts_with("alice@[2Jweb1:22"), "{t}");
        assert!(!t.chars().any(char::is_control));
        assert_eq!(v.group.as_deref(), Some("group"));

        for bad in [
            via("-oProxyCommand=x"),
            via("web 1"),
            via("web1\u{1b}"),
            via(&"a".repeat(300)),
            via(""),
        ] {
            assert!(pane_via(&bad).is_none(), "{:?}", bad.alias);
        }
        let mut x = via("web1");
        x.run = "not a run".into();
        assert!(pane_via(&x).is_none());
        let mut x = via("web1");
        x.marks = "always".into();
        assert!(pane_via(&x).is_none());
        let mut x = via("web1");
        x.source = "Not A Plugin".into();
        assert!(pane_via(&x).is_none());
        let mut x = via("web1");
        x.env = Some("docker:x".into());
        assert!(pane_via(&x).is_none());
    }
}
