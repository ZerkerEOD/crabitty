//! The WIT types of the `ui`, `profiles`, `palette` and `terminal`
//! interfaces the plugin uses (`crates/plugin-api/wit/`), with their value
//! encoding (WIRE.md 5: field order and case order as declared), and the
//! calls that carry them. Every string is cut to the WIT's limits here
//! (and the host cuts again), so a model the plugin sends always fits
//! the panel model's limits (plugins spec 6.6.1).

use crabitty_plugin_rpc::api::KeyValue;
use crabitty_plugin_rpc::value::{Reader, Value, ValueError, Writer};

use crate::host::{HostApi, HostError, call_result};

/// Cuts to `n` characters, removing control and bidirectional-formatting
/// characters.
pub fn clip(s: &str, n: usize) -> String {
    let clean = crate::classify::sanitise(s);
    let mut out: String = clean
        .chars()
        .filter(|c| *c != '\n' && *c != '\t')
        .take(n)
        .collect();
    if clean.chars().count() > n && n > 1 {
        out.pop();
        out.push('…');
    }
    out
}

/// A path as a person reads it: a file in a home folder is written with
/// `~` (`/home/<name>/x`, `/Users/<name>/x`, `/root/x`, `C:\Users\<name>\x`
/// and a WSL share's `\home\<name>\x`). For display only: the plugin
/// process has no home directory of its own, so the shape decides, and
/// every path it reads or writes stays as it was.
pub fn show_path(p: &str) -> String {
    if p.starts_with('~') {
        return p.to_owned();
    }
    let home_rest = |rest: &str, sep: char| -> Option<String> {
        let (name, rest) = rest.split_once(sep).unwrap_or((rest, ""));
        (!name.is_empty()).then(|| {
            if rest.is_empty() {
                "~".to_owned()
            } else {
                format!("~{sep}{rest}")
            }
        })
    };
    if p == "/root" {
        return "~".into();
    }
    if let Some(rest) = p.strip_prefix("/root/") {
        return format!("~/{rest}");
    }
    for prefix in ["/home/", "/Users/"] {
        if let Some(s) = p.strip_prefix(prefix).and_then(|r| home_rest(r, '/')) {
            return s;
        }
    }
    let b = p.as_bytes();
    if b.len() > 9
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && matches!(b[2], b'\\' | b'/')
        && p.get(3..8).is_some_and(|u| u.eq_ignore_ascii_case("users"))
        && matches!(b[8], b'\\' | b'/')
        && let Some(s) = home_rest(&p[9..], b[8] as char)
    {
        return s;
    }
    for share in [r"\\wsl.localhost\", r"\\wsl$\"] {
        if let Some(rest) = p.strip_prefix(share)
            && let Some((_, rest)) = rest.split_once('\\')
            && let Some(rest) = rest.strip_prefix(r"home\")
            && let Some(s) = home_rest(rest, '\\')
        {
            return s.replace('\\', "/");
        }
    }
    p.to_owned()
}

/// As [`clip`], keeping line breaks (text panels, notes).
pub fn clip_block(s: &str, max_bytes: usize) -> String {
    let clean = crate::classify::sanitise(s);
    if clean.len() <= max_bytes {
        return clean;
    }
    let mut end = max_bytes.saturating_sub(4);
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n…", &clean[..end])
}

macro_rules! wit_enum {
    ($(#[$m:meta])* $name:ident { $($(#[$vm:meta])* $v:ident = $i:expr),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name { $($(#[$vm])* $v),+ }
        impl Value for $name {
            fn encode(&self, w: &mut Vec<u8>) {
                w.uleb(match self { $(Self::$v => $i),+ });
            }
            fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
                let n = [$($i),+].len() as u32;
                let c = u64::from(r.case(n)?);
                $(if c == $i { return Ok(Self::$v); })+
                unreachable!("case() bounds the index")
            }
        }
    };
}

wit_enum!(
    /// `ui.tone`.
    Tone {
        /// `normal`.
        Normal = 0,
        /// `accent`.
        Accent = 1,
        /// `warning`.
        Warning = 2,
        /// `error`.
        Error = 3,
    }
);

wit_enum!(
    /// `ui.urgency`.
    Urgency {
        /// `low`.
        Low = 0,
        /// `normal`.
        Normal = 1,
        /// `critical`.
        Critical = 2,
    }
);

wit_enum!(
    /// `terminal.placement`.
    Placement {
        /// `new-tab`.
        NewTab = 0,
        /// `split-right`.
        SplitRight = 1,
        /// `split-down`.
        SplitDown = 2,
        /// `new-window`.
        NewWindow = 3,
    }
);

macro_rules! wit_record {
    ($(#[$m:meta])* $name:ident { $($(#[$fm:meta])* $f:ident : $t:ty),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Debug, PartialEq, Eq)]
        pub struct $name { $($(#[$fm])* pub $f: $t),+ }
        impl Value for $name {
            fn encode(&self, w: &mut Vec<u8>) { $(self.$f.encode(w);)+ }
            fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
                Ok(Self { $($f: <$t>::decode(r)?),+ })
            }
        }
    };
}

wit_record!(
    /// `ui.status`.
    Status {
        /// At most 48 characters.
        text: String,
        /// At most 256.
        tooltip: Option<String>,
        /// One of this plugin's actions (`name[:arg]`).
        action: Option<String>,
        /// Weight.
        tone: Tone,
    }
);

wit_record!(
    /// `ui.pick-item`.
    PickItem {
        /// Returned when picked (≤ 256 bytes).
        id: String,
        /// ≤ 128 characters.
        title: String,
        /// ≤ 128 characters.
        detail: Option<String>,
        /// Matched, not shown.
        keywords: String,
    }
);

wit_record!(
    /// `ui.confirm-prompt`.
    ConfirmPrompt {
        /// Title.
        title: String,
        /// Detail.
        detail: String,
        /// The accept button's label.
        accept_label: String,
        /// Destructive.
        destructive: bool,
    }
);

wit_record!(
    /// `ui.text-prompt`.
    TextPrompt {
        /// Label.
        label: String,
        /// Initial text.
        initial: String,
        /// Not echoed.
        secret: bool,
    }
);

/// `ui.prompt`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Prompt {
    /// `confirm`.
    Confirm(ConfirmPrompt),
    /// `text`.
    Text(TextPrompt),
    /// `pick` (≤ 10000 items).
    Pick(Vec<PickItem>),
}

impl Value for Prompt {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Confirm(c) => {
                w.uleb(0);
                c.encode(w);
            }
            Self::Text(t) => {
                w.uleb(1);
                t.encode(w);
            }
            Self::Pick(p) => {
                w.uleb(2);
                p.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(3)? {
            0 => Self::Confirm(ConfirmPrompt::decode(r)?),
            1 => Self::Text(TextPrompt::decode(r)?),
            _ => Self::Pick(Vec::decode(r)?),
        })
    }
}

wit_record!(
    /// `ui.button`.
    Button {
        /// ≤ 64 bytes.
        id: String,
        /// ≤ 32 characters.
        label: String,
        /// Weight.
        tone: Tone,
    }
);

impl Button {
    /// A button.
    pub fn new(id: &str, label: &str, tone: Tone) -> Self {
        Self {
            id: id.into(),
            label: clip(label, 32),
            tone,
        }
    }
}

wit_record!(
    /// `ui.list-row`.
    ListRow {
        /// ≤ 256 bytes, unique.
        id: String,
        /// Title (≤ 128 characters in the panel model).
        title: String,
        /// ≤ 256 characters.
        detail: Option<String>,
        /// ≤ 64 characters.
        group: Option<String>,
        /// ≤ 4 of ≤ 16 characters.
        badges: Vec<String>,
        /// Weight.
        tone: Tone,
    }
);

/// `ui.field-kind`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldKind {
    /// One line; `true`: secret.
    Text(bool),
    /// Several lines.
    Multiline,
    /// On/off.
    Toggle,
    /// `min..=max`.
    Integer(i64, i64),
    /// (value, label) choices.
    Choice(Vec<(String, String)>),
}

impl Value for FieldKind {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Text(s) => {
                w.uleb(0);
                w.bool(*s);
            }
            Self::Multiline => w.uleb(1),
            Self::Toggle => w.uleb(2),
            Self::Integer(a, b) => {
                w.uleb(3);
                w.sleb(*a);
                w.sleb(*b);
            }
            Self::Choice(c) => {
                w.uleb(4);
                c.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(5)? {
            0 => Self::Text(r.bool()?),
            1 => Self::Multiline,
            2 => Self::Toggle,
            3 => Self::Integer(r.s64()?, r.s64()?),
            _ => Self::Choice(Vec::decode(r)?),
        })
    }
}

wit_record!(
    /// `ui.field`.
    Field {
        /// ≤ 64 bytes.
        id: String,
        /// Label.
        label: String,
        /// Help text.
        help: Option<String>,
        /// Widget.
        kind: FieldKind,
        /// Current value as text.
        value: String,
        /// Validation message.
        error: Option<String>,
    }
);

wit_record!(
    /// `ui.row-event`.
    RowEvent {
        /// Panel.
        panel: String,
        /// Row id.
        row: String,
        /// Row-action id; empty for activation.
        action: String,
    }
);

wit_record!(
    /// `ui.form-event`.
    FormEvent {
        /// Panel.
        panel: String,
        /// Button id.
        button: String,
        /// Field values.
        values: Vec<(String, String)>,
    }
);

impl FormEvent {
    /// The value of field `id` (empty if absent).
    pub fn get(&self, id: &str) -> &str {
        self.values
            .iter()
            .find(|(k, _)| k == id)
            .map_or("", |(_, v)| v.as_str())
    }
}

/// `ui.ui-event` (delivered by `guest.on-ui`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiEvent {
    /// A confirm prompt answered.
    Confirmed(u64, bool),
    /// A text prompt answered.
    Text(u64, String),
    /// A pick prompt answered.
    Picked(u64, String),
    /// A prompt dismissed.
    Cancelled(u64),
    /// (panel, button).
    Button(String, String),
    /// A row activated.
    Row(RowEvent),
    /// A form submitted.
    Submitted(FormEvent),
    /// A panel closed by the user.
    PanelClosed(String),
    /// A file dialog answered.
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
                w.string(s);
            }
            Self::Picked(p, s) => {
                w.uleb(2);
                p.encode(w);
                w.string(s);
            }
            Self::Cancelled(p) => {
                w.uleb(3);
                p.encode(w);
            }
            Self::Button(a, b) => {
                w.uleb(4);
                w.string(a);
                w.string(b);
            }
            Self::Row(r) => {
                w.uleb(5);
                r.encode(w);
            }
            Self::Submitted(f) => {
                w.uleb(6);
                f.encode(w);
            }
            Self::PanelClosed(p) => {
                w.uleb(7);
                w.string(p);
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
            5 => Self::Row(RowEvent::decode(r)?),
            6 => Self::Submitted(FormEvent::decode(r)?),
            7 => Self::PanelClosed(r.string()?),
            _ => Self::FileChosen(r.u64()?, r.u64()?),
        })
    }
}

wit_record!(
    /// `terminal.open-request`.
    OpenRequest {
        /// A profile name.
        profile: Option<String>,
        /// Program and arguments (never through a shell).
        argv: Option<Vec<String>>,
        /// Starting directory.
        cwd: Option<String>,
        /// Where.
        placement: Placement,
        /// Target window.
        window: Option<u64>,
    }
);

wit_record!(
    /// `profiles.profile`.
    Profile {
        /// 1 to 64 characters, no `/`.
        name: String,
        /// Program and arguments.
        argv: Vec<String>,
        /// Starting directory.
        cwd: Option<String>,
        /// Extra environment.
        env: Vec<KeyValue>,
        /// Palette keywords.
        keywords: String,
        /// Theme.
        theme: Option<String>,
    }
);

wit_record!(
    /// `palette.entry`.
    Entry {
        /// A declared action of this plugin.
        action: String,
        /// Its argument (1 to 200 bytes).
        argument: Option<String>,
        /// ≤ 128 characters.
        title: String,
        /// Matched, not shown.
        keywords: String,
    }
);

/// Panel model limits (plugins spec 6.6.1, `plugin_ui::limits`).
pub mod limits {
    /// Rows in a list.
    pub const ROWS: usize = 10_000;
    /// Row title characters.
    pub const ROW_TITLE: usize = 128;
    /// Row detail characters.
    pub const ROW_DETAIL: usize = 256;
    /// Group characters.
    pub const GROUP: usize = 64;
    /// Badges per row.
    pub const BADGES: usize = 4;
    /// Badge characters.
    pub const BADGE: usize = 16;
    /// Buttons, row actions.
    pub const BUTTONS: usize = 8;
    /// Id bytes.
    pub const ID: usize = 256;
    /// Form fields.
    pub const FIELDS: usize = 64;
    /// One-line value characters.
    pub const VALUE: usize = 4096;
    /// Multi-line value bytes.
    pub const MULTILINE: usize = 64 << 10;
    /// Text panel bytes.
    pub const TEXT: usize = 1 << 20;
    /// Panel title characters.
    pub const TITLE: usize = 128;
    /// Profiles.
    pub const PROFILES: usize = 1000;
    /// Profile name characters.
    pub const PROFILE_NAME: usize = 64;
    /// Palette entries.
    pub const ENTRIES: usize = 1000;
    /// Palette argument bytes.
    pub const ARGUMENT: usize = 200;
    /// Pick items.
    pub const PICK: usize = 10_000;
}

/// `ui.notify`.
pub fn notify<H: HostApi + ?Sized>(
    h: &mut H,
    title: &str,
    body: &str,
    urgency: Urgency,
) -> Result<(), HostError> {
    call_result(
        h,
        "ui.notify",
        (clip(title, 64), clip(body, 256), urgency).to_bytes(),
    )
}

/// `ui.set-status` for every window.
pub fn set_status<H: HostApi + ?Sized>(
    h: &mut H,
    item: &str,
    status: Option<Status>,
) -> Result<(), HostError> {
    call_result(
        h,
        "ui.set-status",
        (item.to_owned(), None::<u64>, status).to_bytes(),
    )
}

/// `ui.open-prompt`; returns the prompt id.
pub fn open_prompt<H: HostApi + ?Sized>(
    h: &mut H,
    window: Option<u64>,
    prompt: Prompt,
) -> Result<u64, HostError> {
    call_result(h, "ui.open-prompt", (window, prompt).to_bytes())
}

// Arguments are encoded one after the other (WIRE.md 4.2); the codec's
// tuples stop at four, so longer argument lists are concatenated.

/// `ui.show-text-panel`.
pub fn show_text<H: HostApi + ?Sized>(
    h: &mut H,
    panel: &str,
    title: &str,
    text: &str,
    buttons: Vec<Button>,
) -> Result<(), HostError> {
    call_result(
        h,
        "ui.show-text-panel",
        [
            panel.to_owned().to_bytes(),
            None::<u64>.to_bytes(),
            clip(title, limits::TITLE).to_bytes(),
            clip_block(text, limits::TEXT).to_bytes(),
            buttons.to_bytes(),
        ]
        .concat(),
    )
}

/// `ui.show-list-panel`.
pub fn show_list<H: HostApi + ?Sized>(
    h: &mut H,
    panel: &str,
    title: &str,
    rows: Vec<ListRow>,
    row_actions: Vec<Button>,
    buttons: Vec<Button>,
) -> Result<(), HostError> {
    call_result(
        h,
        "ui.show-list-panel",
        [
            panel.to_owned().to_bytes(),
            None::<u64>.to_bytes(),
            clip(title, limits::TITLE).to_bytes(),
            rows.to_bytes(),
            row_actions.to_bytes(),
            buttons.to_bytes(),
        ]
        .concat(),
    )
}

/// `ui.show-form-panel`.
pub fn show_form<H: HostApi + ?Sized>(
    h: &mut H,
    panel: &str,
    title: &str,
    fields: Vec<Field>,
    buttons: Vec<Button>,
) -> Result<(), HostError> {
    call_result(
        h,
        "ui.show-form-panel",
        [
            panel.to_owned().to_bytes(),
            None::<u64>.to_bytes(),
            clip(title, limits::TITLE).to_bytes(),
            fields.to_bytes(),
            buttons.to_bytes(),
        ]
        .concat(),
    )
}

/// `ui.close-panel`.
pub fn close_panel<H: HostApi + ?Sized>(h: &mut H, panel: &str) -> Result<(), HostError> {
    call_result(h, "ui.close-panel", (panel.to_owned(),).to_bytes())
}

/// `profiles.set-profiles`.
pub fn set_profiles<H: HostApi + ?Sized>(h: &mut H, p: Vec<Profile>) -> Result<(), HostError> {
    call_result(h, "profiles.set-profiles", (p,).to_bytes())
}

/// `palette.set-entries`.
pub fn set_entries<H: HostApi + ?Sized>(h: &mut H, e: Vec<Entry>) -> Result<(), HostError> {
    call_result(h, "palette.set-entries", (e,).to_bytes())
}

/// `terminal.open`; returns the pane id.
pub fn open_pane<H: HostApi + ?Sized>(h: &mut H, req: OpenRequest) -> Result<u64, HostError> {
    call_result(h, "terminal.open", (req,).to_bytes())
}

/// `settings.get-all`.
pub fn settings<H: HostApi + ?Sized>(h: &mut H) -> Result<Vec<KeyValue>, HostError> {
    call_result(h, "settings.get-all", Vec::new())
}

impl Placement {
    /// The same placement in `terminal3.open-ssh`.
    pub fn wire(self) -> crabitty_plugin_rpc::hosts::Placement {
        use crabitty_plugin_rpc::hosts::Placement as P;
        match self {
            Self::NewTab => P::NewTab,
            Self::SplitRight => P::SplitRight,
            Self::SplitDown => P::SplitDown,
            Self::NewWindow => P::NewWindow,
        }
    }
}

/// `terminal3.open-ssh`: a pane connected to an alias, its argv built by
/// the host; returns the pane id.
pub fn open_ssh<H: HostApi + ?Sized>(
    h: &mut H,
    req: crabitty_plugin_rpc::hosts::SshOpen,
) -> Result<u64, HostError> {
    call_result(
        h,
        crabitty_plugin_rpc::hosts::names::OPEN_SSH,
        (req,).to_bytes(),
    )
}

/// `profiles2.set-profiles`: profiles whose `ssh` facts the host turns
/// into the argv.
pub fn set_profiles2<H: HostApi + ?Sized>(
    h: &mut H,
    p: Vec<crabitty_plugin_rpc::hosts::Profile2>,
) -> Result<(), HostError> {
    call_result(
        h,
        crabitty_plugin_rpc::hosts::names::SET_PROFILES2,
        (p,).to_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodings_round_trip() {
        let e = UiEvent::Submitted(FormEvent {
            panel: "edit".into(),
            button: "save".into(),
            values: vec![("alias".into(), "web".into())],
        });
        assert_eq!(UiEvent::from_bytes(&e.to_bytes()).unwrap(), e);
        for e in [
            UiEvent::Confirmed(7, true),
            UiEvent::Picked(1, "a".into()),
            UiEvent::Cancelled(3),
            UiEvent::Button("hosts".into(), "add".into()),
            UiEvent::PanelClosed("x".into()),
            UiEvent::FileChosen(1, 2),
            UiEvent::Text(4, "f".into()),
        ] {
            assert_eq!(UiEvent::from_bytes(&e.to_bytes()).unwrap(), e);
        }
        let f = Field {
            id: "port".into(),
            label: "Port".into(),
            help: None,
            kind: FieldKind::Integer(1, 65535),
            value: "22".into(),
            error: None,
        };
        assert_eq!(Field::from_bytes(&f.to_bytes()).unwrap(), f);
        // tone `warning` is case 2; placement split-right case 1.
        assert_eq!(Tone::Warning.to_bytes(), [2]);
        assert_eq!(Placement::SplitRight.to_bytes(), [1]);
        // The same case numbers in `terminal3.open-ssh`.
        for p in [
            Placement::NewTab,
            Placement::SplitRight,
            Placement::SplitDown,
            Placement::NewWindow,
        ] {
            assert_eq!(p.wire().to_bytes(), p.to_bytes());
        }
        assert!(Tone::from_bytes(&[4]).is_err());
        let p = Prompt::Pick(vec![PickItem {
            id: "a".into(),
            title: "A".into(),
            detail: None,
            keywords: String::new(),
        }]);
        assert_eq!(Prompt::from_bytes(&p.to_bytes()).unwrap(), p);
        assert_eq!(clip("a\u{202e}bcdef", 4), "abc…");
    }
}
