//! The `plugin`-world host calls of a service plugin (spec 8.3, 8.5;
//! `crates/plugin-rpc/WIRE.md` 5.4): the request is decoded into the same
//! Rust types the component bindings use, and the call runs through the
//! same host implementation ([`PluginCtx`] and its `Host` traits in
//! [`crate::ctx`]): one implementation of every capability check, rate
//! limit, sanitiser and capability-log line for both tiers. A service's
//! instance state (grants, panels, prompts, timers, storage, subscription)
//! is the same [`PluginShared`] a component instance has.
//!
//! Each call gets a fresh [`PluginCtx`] over the shared state (its own
//! fields are per-call: the deadline extension and an empty resource
//! table), so calls on different broker threads never wait for each other.
//!
//! The encodings of the WIT types are here too: the component-model value
//! encoding of [`crabitty_plugin_rpc::value`], field and case order as in
//! the WIT. `flags kinds` is one byte, bit *i* the *i*-th flag in
//! declaration order (the wRPC flags encoding for at most 8 flags).

use std::sync::Arc;

use crabitty_plugin_rpc::call::Response;
use crabitty_plugin_rpc::value::{Reader, Value, ValueError, Writer};

use crate::bindings::plugin::crabitty::plugin::{
    clipboard, events, files, log, net, palette, profiles, secrets, settings, storage, terminal,
    timers, types, ui,
};
use crate::bindings::plugin::exports::crabitty::plugin::guest;
use crate::ctx::PluginCtx;
use crate::env::PluginShared;
use crate::service::HostCalls;

/// A record: the fields in declaration order.
macro_rules! record {
    ($t:ty { $($f:ident),* $(,)? }) => {
        impl Value for $t {
            fn encode(&self, w: &mut Vec<u8>) {
                $( self.$f.encode(w); )*
            }
            fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
                Ok(Self { $( $f: Value::decode(r)?, )* })
            }
        }
    };
}

/// An enum: the case index.
macro_rules! enumeration {
    ($t:ty { $($c:ident),+ $(,)? }) => {
        impl Value for $t {
            fn encode(&self, w: &mut Vec<u8>) {
                const ALL: &[$t] = &[$(<$t>::$c),+];
                let i = ALL.iter().position(|c| c == self).unwrap_or(0);
                w.uleb(i as u64);
            }
            fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
                const ALL: &[$t] = &[$(<$t>::$c),+];
                let i = r.case(ALL.len() as u32)? as usize;
                Ok(ALL[i])
            }
        }
    };
}

/// `types.error`: the same encoding as `plugin_rpc::api::WitError`.
impl Value for types::Error {
    fn encode(&self, w: &mut Vec<u8>) {
        use crabitty_plugin_rpc::api::WitError as W;
        let e = match self.clone() {
            Self::Denied(s) => W::Denied(s),
            Self::Invalid(s) => W::Invalid(s),
            Self::Gone => W::Gone,
            Self::Limited => W::Limited,
            Self::Quota => W::Quota,
            Self::Cancelled => W::Cancelled,
            Self::Unsupported(s) => W::Unsupported(s),
            Self::Other(s) => W::Other(s),
        };
        e.encode(w);
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        use crabitty_plugin_rpc::api::WitError as W;
        Ok(match W::decode(r)? {
            W::Denied(s) => Self::Denied(s),
            W::Invalid(s) => Self::Invalid(s),
            W::Gone => Self::Gone,
            W::Limited => Self::Limited,
            W::Quota => Self::Quota,
            W::Cancelled => Self::Cancelled,
            W::Unsupported(s) => Self::Unsupported(s),
            W::Other(s) => Self::Other(s),
        })
    }
}

record!(types::KeyValue { key, value });
enumeration!(types::LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error
});

record!(terminal::PaneInfo {
    id,
    tab,
    window,
    title,
    cwd,
    foreground,
    profile,
    rows,
    cols,
    focused,
    integrated,
    opened_by_caller,
});
enumeration!(terminal::SendMode { Paste, Typed });
enumeration!(terminal::Placement {
    NewTab,
    SplitRight,
    SplitDown,
    NewWindow
});
record!(terminal::OpenRequest {
    profile,
    argv,
    cwd,
    placement,
    window
});
record!(profiles::Profile {
    name,
    argv,
    cwd,
    env,
    keywords,
    theme
});

impl Value for events::Kinds {
    fn encode(&self, w: &mut Vec<u8>) {
        w.byte(crate::events::bit(*self));
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(crate::events::kinds(r.byte()?))
    }
}

record!(events::Command {
    pane,
    tab,
    window,
    command_line,
    cwd,
    exit_code,
    started,
    finished,
    duration_ms,
});
record!(events::OutputLines { pane, lines });
record!(events::RecordedOutput {
    pane,
    offset_ms,
    data
});
record!(events::LostEvents { kinds, count });

impl Value for events::Event {
    fn encode(&self, w: &mut Vec<u8>) {
        use events::Event as E;
        match self {
            E::PaneOpened(v) => {
                w.uleb(0);
                v.encode(w);
            }
            E::PaneClosed(v) => {
                w.uleb(1);
                v.encode(w);
            }
            E::PaneFocused(v) => {
                w.uleb(2);
                v.encode(w);
            }
            E::TitleChanged(v) => {
                w.uleb(3);
                v.encode(w);
            }
            E::CwdChanged(v) => {
                w.uleb(4);
                v.encode(w);
            }
            E::CommandFinished(v) => {
                w.uleb(5);
                v.encode(w);
            }
            E::Output(v) => {
                w.uleb(6);
                v.encode(w);
            }
            E::Bell(v) => {
                w.uleb(7);
                v.encode(w);
            }
            E::SettingsChanged => w.uleb(8),
            E::AppearanceChanged(v) => {
                w.uleb(9);
                v.encode(w);
            }
            E::Lost(v) => {
                w.uleb(10);
                v.encode(w);
            }
            E::Recorded(v) => {
                w.uleb(11);
                v.encode(w);
            }
            E::RecordingChanged(v) => {
                w.uleb(12);
                v.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        use events::Event as E;
        Ok(match r.case(13)? {
            0 => E::PaneOpened(Value::decode(r)?),
            1 => E::PaneClosed(Value::decode(r)?),
            2 => E::PaneFocused(Value::decode(r)?),
            3 => E::TitleChanged(Value::decode(r)?),
            4 => E::CwdChanged(Value::decode(r)?),
            5 => E::CommandFinished(Value::decode(r)?),
            6 => E::Output(Value::decode(r)?),
            7 => E::Bell(Value::decode(r)?),
            8 => E::SettingsChanged,
            9 => E::AppearanceChanged(Value::decode(r)?),
            10 => E::Lost(Value::decode(r)?),
            11 => E::Recorded(Value::decode(r)?),
            _ => E::RecordingChanged(Value::decode(r)?),
        })
    }
}

enumeration!(ui::Tone {
    Normal,
    Accent,
    Warning,
    Error
});
enumeration!(ui::Urgency {
    Low,
    Normal,
    Critical
});
enumeration!(ui::FileDialogMode { Open, Save });
record!(ui::Status {
    text,
    tooltip,
    action,
    tone
});
record!(ui::PickItem {
    id,
    title,
    detail,
    keywords
});
record!(ui::ConfirmPrompt {
    title,
    detail,
    accept_label,
    destructive
});
record!(ui::TextPrompt {
    label,
    initial,
    secret
});
record!(ui::Button { id, label, tone });
record!(ui::ListRow {
    id,
    title,
    detail,
    group,
    badges,
    tone
});
record!(ui::Field {
    id,
    label,
    help,
    kind,
    value,
    error
});
record!(ui::RowEvent { panel, row, action });
record!(ui::FormEvent {
    panel,
    button,
    values
});

impl Value for ui::Prompt {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Confirm(v) => {
                w.uleb(0);
                v.encode(w);
            }
            Self::Text(v) => {
                w.uleb(1);
                v.encode(w);
            }
            Self::Pick(v) => {
                w.uleb(2);
                v.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(3)? {
            0 => Self::Confirm(Value::decode(r)?),
            1 => Self::Text(Value::decode(r)?),
            _ => Self::Pick(Value::decode(r)?),
        })
    }
}

impl Value for ui::FieldKind {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Text(v) => {
                w.uleb(0);
                v.encode(w);
            }
            Self::Multiline => w.uleb(1),
            Self::Toggle => w.uleb(2),
            Self::Integer(v) => {
                w.uleb(3);
                v.encode(w);
            }
            Self::Choice(v) => {
                w.uleb(4);
                v.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(5)? {
            0 => Self::Text(Value::decode(r)?),
            1 => Self::Multiline,
            2 => Self::Toggle,
            3 => Self::Integer(Value::decode(r)?),
            _ => Self::Choice(Value::decode(r)?),
        })
    }
}

impl Value for ui::UiEvent {
    fn encode(&self, w: &mut Vec<u8>) {
        match self {
            Self::Confirmed(v) => {
                w.uleb(0);
                v.encode(w);
            }
            Self::Text(v) => {
                w.uleb(1);
                v.encode(w);
            }
            Self::Picked(v) => {
                w.uleb(2);
                v.encode(w);
            }
            Self::Cancelled(v) => {
                w.uleb(3);
                v.encode(w);
            }
            Self::Button(v) => {
                w.uleb(4);
                v.encode(w);
            }
            Self::Row(v) => {
                w.uleb(5);
                v.encode(w);
            }
            Self::Submitted(v) => {
                w.uleb(6);
                v.encode(w);
            }
            Self::PanelClosed(v) => {
                w.uleb(7);
                v.encode(w);
            }
            Self::FileChosen(v) => {
                w.uleb(8);
                v.encode(w);
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, ValueError> {
        Ok(match r.case(9)? {
            0 => Self::Confirmed(Value::decode(r)?),
            1 => Self::Text(Value::decode(r)?),
            2 => Self::Picked(Value::decode(r)?),
            3 => Self::Cancelled(Value::decode(r)?),
            4 => Self::Button(Value::decode(r)?),
            5 => Self::Row(Value::decode(r)?),
            6 => Self::Submitted(Value::decode(r)?),
            7 => Self::PanelClosed(Value::decode(r)?),
            _ => Self::FileChosen(Value::decode(r)?),
        })
    }
}

record!(palette::Entry {
    action,
    argument,
    title,
    keywords
});
record!(net::Request {
    method,
    url,
    headers,
    body,
    timeout_ms
});
record!(net::Response {
    status,
    headers,
    body
});
record!(guest::ActionContext { window, pane });

/// Decodes the arguments of `name`, runs `f`, encodes its result.
fn run<A: Value, T: Value>(name: &str, args: &[u8], f: impl FnOnce(A) -> T) -> Response {
    match A::from_bytes(args) {
        Ok(a) => Response::Returned(f(a).to_bytes()),
        Err(e) => Response::Failed(format!("{name}: {e}")),
    }
}

/// Runs one host call of the `plugin` world through the component host's
/// implementation. `None` when `name` is not one of them.
pub fn dispatch(ctx: &mut PluginCtx, name: &str, args: &[u8]) -> Option<Response> {
    use clipboard::Host as _;
    use events::Host as _;
    use net::Host as _;
    use palette::Host as _;
    use profiles::Host as _;
    use settings::Host as _;
    use storage::Host as _;
    use terminal::Host as _;
    use timers::Host as _;
    use ui::Host as _;
    let c = ctx;
    Some(match name {
        "log.write" => run(name, args, |(l, m): (types::LogLevel, String)| {
            log::Host::write(c, l, m);
        }),
        "terminal.list-panes" => run(name, args, |()| c.list_panes()),
        "terminal.pane" => run(name, args, |(p,): (u64,)| c.pane(p)),
        "terminal.read-rows" => run(name, args, |(p, s, n): (u64, u32, u32)| {
            c.read_rows(p, s, n)
        }),
        "terminal.send-text" => run(
            name,
            args,
            |(p, t, m): (u64, String, terminal::SendMode)| c.send_text(p, t, m),
        ),
        "terminal.open" => run(name, args, |(r,): (terminal::OpenRequest,)| c.open(r)),
        "terminal.focus" => run(name, args, |(p,): (u64,)| terminal::Host::focus(c, p)),
        "profiles.set-profiles" => run(name, args, |(l,): (Vec<profiles::Profile>,)| {
            c.set_profiles(l)
        }),
        "events.subscribe" => run(name, args, |(k, p): (events::Kinds, Option<Vec<u64>>)| {
            c.subscribe(k, p)
        }),
        "ui.notify" => run(name, args, |(t, b, u): (String, String, ui::Urgency)| {
            c.notify(t, b, u)
        }),
        "ui.set-status" => run(
            name,
            args,
            |(i, w, s): (String, Option<u64>, Option<ui::Status>)| c.set_status(i, w, s),
        ),
        "ui.open-prompt" => run(name, args, |(w, p): (Option<u64>, ui::Prompt)| {
            c.open_prompt(w, p)
        }),
        "ui.close-prompt" => run(name, args, |(i,): (u64,)| c.close_prompt(i)),
        "ui.show-text-panel" => run(
            name,
            args,
            |(p, w, t, x, b): (String, Option<u64>, String, String, Vec<ui::Button>)| {
                c.show_text_panel(p, w, t, x, b)
            },
        ),
        "ui.show-list-panel" => run(
            name,
            args,
            |(p, w, t, rows, ra, b): (
                String,
                Option<u64>,
                String,
                Vec<ui::ListRow>,
                Vec<ui::Button>,
                Vec<ui::Button>,
            )| c.show_list_panel(p, w, t, rows, ra, b),
        ),
        "ui.show-form-panel" => run(
            name,
            args,
            |(p, w, t, f, b): (String, Option<u64>, String, Vec<ui::Field>, Vec<ui::Button>)| {
                c.show_form_panel(p, w, t, f, b)
            },
        ),
        "ui.close-panel" => run(name, args, |(p,): (String,)| c.close_panel(p)),
        "ui.choose-file" => run(
            name,
            args,
            |(m, t, s): (ui::FileDialogMode, String, Option<String>)| c.choose_file(m, t, s),
        ),
        "palette.set-entries" => run(name, args, |(e,): (Vec<palette::Entry>,)| c.set_entries(e)),
        "storage.get" => run(name, args, |(k,): (String,)| storage::Host::get(c, k)),
        "storage.set" => run(name, args, |(k, v): (String, Vec<u8>)| {
            storage::Host::set(c, k, v)
        }),
        "storage.delete" => run(name, args, |(k,): (String,)| storage::Host::delete(c, k)),
        "storage.keys" => run(name, args, |(p,): (String,)| c.keys(p)),
        "storage.read-file" => run(name, args, |(p,): (String,)| c.read_file(p)),
        "storage.write-file" => run(name, args, |(p, v): (String, Vec<u8>)| c.write_file(p, v)),
        "storage.append-file" => run(name, args, |(p, v): (String, Vec<u8>)| c.append_file(p, v)),
        "storage.remove" => run(name, args, |(p,): (String,)| c.remove(p)),
        "storage.list-dir" => run(name, args, |(p,): (String,)| c.list_dir(p)),
        "files.read" => run(name, args, |(h,): (u64,)| files::Host::read(c, h)),
        "files.write" => run(name, args, |(h, v): (u64, Vec<u8>)| {
            files::Host::write(c, h, v)
        }),
        "secrets.get" => run(name, args, |(n,): (String,)| secrets::Host::get(c, n)),
        "secrets.set" => run(name, args, |(n, v): (String, String)| {
            secrets::Host::set(c, n, v)
        }),
        "secrets.delete" => run(name, args, |(n,): (String,)| secrets::Host::delete(c, n)),
        "net.fetch" => run(name, args, |(r,): (net::Request,)| c.fetch(r)),
        "clipboard.write-text" => run(name, args, |(t,): (String,)| c.write_text(t)),
        "clipboard.read-text" => run(name, args, |()| c.read_text()),
        "timers.start" => run(name, args, |(d, r): (u32, bool)| c.start(d, r)),
        "timers.cancel" => run(name, args, |(i,): (u64,)| c.cancel(i)),
        "settings.get-all" => run(name, args, |()| c.get_all()),
        _ => return None,
    })
}

/// The service supervisor's [`HostCalls`] for one running instance.
#[derive(Debug)]
pub struct ServiceHostCalls {
    shared: Arc<PluginShared>,
}

impl ServiceHostCalls {
    /// Calls of the instance whose state is `shared`.
    pub fn new(shared: Arc<PluginShared>) -> Self {
        Self { shared }
    }
}

impl HostCalls for ServiceHostCalls {
    fn call(&self, plugin: &str, name: &str, args: &[u8]) -> Option<Response> {
        if plugin != self.shared.id {
            return None;
        }
        let mut ctx = PluginCtx::new(self.shared.clone());
        match dispatch(&mut ctx, name, args) {
            Some(r) => Some(r),
            // API 1.1 (`plugin_rpc::remote::names::HOST_1_1`), then API
            // 1.3 (`plugin_rpc::views::names::HOST`, `capture::names::HOST`),
            // then API 1.6 (`plugin_rpc::hosts::names::HOST`), then API
            // 1.7 (`plugin_rpc::status::names::HOST`), then API 1.8
            // (`plugin_rpc::own::names::HOST`).
            None => crate::remote::dispatch(&mut ctx, name, args)
                .or_else(|| crate::calls_1_3::dispatch(&mut ctx, name, args))
                .or_else(|| crate::calls_1_6::dispatch(&mut ctx, name, args))
                .or_else(|| crate::calls_1_7::dispatch(&mut ctx, name, args))
                .or_else(|| crate::calls_1_8::dispatch(&mut ctx, name, args)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_round_trip() {
        let e = events::Event::Lost(events::LostEvents {
            kinds: events::Kinds::OUTPUT | events::Kinds::COMMANDS,
            count: 7,
        });
        let b = e.to_bytes();
        assert_eq!(b, [10, 0b0000_1100, 7]);
        assert_eq!(
            format!("{:?}", events::Event::from_bytes(&b)),
            format!("{:?}", Ok::<_, ValueError>(e))
        );
        let p = ui::Prompt::Text(ui::TextPrompt {
            label: "L".into(),
            initial: String::new(),
            secret: true,
        });
        assert_eq!(
            format!("{:?}", ui::Prompt::from_bytes(&p.to_bytes())),
            format!("{:?}", Ok::<_, ValueError>(p))
        );
        let f = ui::FieldKind::Integer((-5, 9));
        assert_eq!(
            format!("{:?}", ui::FieldKind::from_bytes(&f.to_bytes())),
            format!("{:?}", Ok::<_, ValueError>(f))
        );
        assert_eq!(ui::Tone::from_bytes(&[3]), Ok(ui::Tone::Error));
        assert!(ui::Tone::from_bytes(&[4]).is_err());
        let ev = ui::UiEvent::FileChosen((3, 4));
        assert_eq!(
            format!("{:?}", ui::UiEvent::from_bytes(&ev.to_bytes())),
            format!("{:?}", Ok::<_, ValueError>(ev))
        );
        let err = types::Error::Denied("x".into());
        assert_eq!(err.to_bytes(), [0, 1, b'x']);
    }
}
