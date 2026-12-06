//! The close question, the confirmation of Close all, the help window, the
//! settings window's key lists and status bar lists, the status bar in a
//! window and the menus, each opened once on the runner's desktop: what it
//! shows is read back, it is answered, and what the answer did is checked.
//!
//! The task dialogs run their own modal loop; the tests answer them with
//! `sys::dialogs::script` (queued answers given from the dialog's own
//! callback or timer) under a watchdog that closes a dialog nobody
//! answered. The test binary has no manifest, so each dialog test opens
//! its dialogs inside a ComCtl32 6 activation context, as the release
//! executable's manifest gives it. Every test prints what it observed
//! (`OBSERVED:`) and skips with a visible `SKIPPED` line where the
//! session refuses windows. Config and data live in folders of the
//! system's temporary directory.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crabitty_core::chrome::{CaptionMode, ChromeHit};
use crabitty_core::input::{Modifiers, MouseButton};
use crabitty_core::render::{Renderer, SurfaceSize};
use crabitty_core::{
    ClipboardKind, ClipboardToken, CloseAllPrompt, CloseChoice, ClosePrompt, ExitStatus, Host,
    InputEvent, LaunchOptions, MenuItem, MouseInput, MouseInputKind, Pane, PaneOptions,
    PointerShape, PromptId, SessionLine, SessionList, TerminalWindow, Waker, WinSize,
};
use crabitty_vt_core::Size;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    LB_SETCURSEL, MSG, WINDOW_EX_STYLE, WM_KEYDOWN, WS_OVERLAPPEDWINDOW,
};

use super::sys::dialogs::script::{self, Answer, Button, Shown};
use super::sys::dialogs::{self, CLOSE_ALL_ID, CLOSE_ID, DETACH_ID};
use super::sys::testing::{self, ComCtl6, Watchdog};
use super::sys::{self, WindowClass, WindowProc, ui};
use super::{help, settings};
use crate::caption::{self, ht};
use crate::menu::{Entry, PopupMenu};

/// The dialogs' window title, as the shell passes it.
const TITLE: &str = crabitty_brand::PRODUCT_NAME;
/// IDCANCEL, the task dialogs' Cancel.
const CANCEL: i32 = 2;
/// BN_CLICKED, LBN_SELCHANGE.
const BN_CLICKED: u16 = 0;
const LBN_SELCHANGE: u16 = 1;
/// How long a test may wait for its dialogs before the watchdog closes
/// them.
const DIALOG_LIMIT: Duration = Duration::from_secs(90);

/// The tests that use the process's session connector (installed for the
/// menu, absent for Close all from the action) run one at a time.
static CONNECTOR_LOCK: Mutex<()> = Mutex::new(());

fn say(key: &str, value: impl std::fmt::Display) {
    println!("OBSERVED: {key}: {value}");
}

fn skip(what: &str, why: impl std::fmt::Display) {
    eprintln!("SKIPPED {what}: {why} (no interactive desktop in this session?)");
}

/// A fresh folder of the system's temporary directory for this test.
fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "{}-shell-dialogs-{tag}-{}",
        crabitty_brand::DIR_NAME,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch folder");
    dir
}

/// The window that owns the dialogs: hidden, no behaviour of its own.
struct Owner;

impl WindowProc for Owner {
    type Deferred = ();

    fn message(
        &mut self,
        _hwnd: HWND,
        _msg: u32,
        _wparam: WPARAM,
        _lparam: LPARAM,
        _deferred: &mut Vec<()>,
    ) -> Option<LRESULT> {
        None
    }

    fn run_deferred(_state: &RefCell<Self>, _hwnd: HWND, _op: ()) {}
}

fn owner(name: &str) -> Option<(WindowClass<Owner>, sys::Window<Owner>)> {
    let class = match WindowClass::<Owner>::register(name) {
        Ok(c) => c,
        Err(e) => {
            skip(name, e);
            return None;
        }
    };
    match class.create(
        "dialog owner",
        WS_OVERLAPPEDWINDOW,
        WINDOW_EX_STYLE(0),
        Owner,
    ) {
        Ok(w) => Some((class, w)),
        Err(e) => {
            skip(name, e);
            None
        }
    }
}

/// The ComCtl32 6 context for `what`, or a visible skip.
fn comctl6(what: &str) -> Option<ComCtl6> {
    match ComCtl6::activate(&scratch(&what.replace(' ', "-"))) {
        Ok(c) => {
            let kind = dialogs::prompt_kind();
            say(
                &format!("{what}: prompt inside the ComCtl32 6 context"),
                format!("{kind:?}"),
            );
            if kind != dialogs::PromptKind::TaskDialog {
                skip(what, "TaskDialogIndirect not found even with ComCtl32 6");
                return None;
            }
            Some(c)
        }
        Err(e) => {
            skip(what, e);
            None
        }
    }
}

fn show_buttons(b: &[Button]) -> String {
    b.iter()
        .map(|b| {
            format!(
                "{}#{}{}",
                b.text,
                b.id,
                if b.enabled { "" } else { " (disabled)" }
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn report(what: &str, s: &Shown) {
    say(&format!("{what}: kind"), s.kind);
    say(&format!("{what}: title asked for"), &s.title);
    say(&format!("{what}: window title"), &s.window_title);
    say(&format!("{what}: heading"), &s.main);
    say(&format!("{what}: content"), s.content.replace('\n', " | "));
    if !s.expanded.is_empty() {
        say(&format!("{what}: list"), s.expanded.replace('\n', " | "));
    }
    if !s.footer.is_empty() {
        say(&format!("{what}: footer"), &s.footer);
    }
    if !s.tick.is_empty() {
        say(&format!("{what}: tick box"), &s.tick);
    }
    say(&format!("{what}: default button"), s.default_button);
    say(&format!("{what}: buttons"), show_buttons(&s.buttons));
    if !s.after_tick.is_empty() {
        say(
            &format!("{what}: buttons after the tick"),
            show_buttons(&s.after_tick),
        );
    }
    if !s.statics.is_empty() {
        say(&format!("{what}: texts"), format!("{:?}", s.statics));
        say(&format!("{what}: field at first"), &s.start);
        say(&format!("{what}: typed"), format!("{:?}", s.fields));
    }
    say(&format!("{what}: pressed"), format!("{:?}", s.pressed));
    say(&format!("{what}: still open after the press"), s.still_open);
}

/// The one dialog shown since the last call, reported under `what`.
fn one_shown(what: &str) -> Shown {
    let mut shown = script::take_shown();
    assert_eq!(
        shown.len(),
        1,
        "{what}: one dialog expected, saw {:?}",
        shown.iter().map(|s| s.kind).collect::<Vec<_>>()
    );
    let s = shown.remove(0);
    report(what, &s);
    s
}

/// The button whose text is `text` (a command link's first line; an
/// access key's `&` is left out).
fn button<'a>(b: &'a [Button], text: &str) -> Option<&'a Button> {
    b.iter()
        .find(|b| b.text.replace('&', "").lines().next().unwrap_or("") == text)
}

/// Whether the open dialog's buttons were found as windows of their own.
/// How a task dialog hosts its buttons is the system's own matter: where
/// none is found, the checks of single buttons are left out, said in the
/// log, and the answers the dialog returned stand for them.
fn buttons_found(what: &str, s: &Shown) -> bool {
    if s.buttons.is_empty() {
        say(
            &format!("{what}: NOT CHECKED"),
            "no button window was found inside the dialog; its buttons were not read back",
        );
    }
    !s.buttons.is_empty()
}

// ------------------------------------------------------------ prompts

/// The question of a window that shows a session, in the core's words
/// (`crates/core/src/window/close.rs`, `prompt`), with two other sessions.
fn session_prompt() -> ClosePrompt {
    ClosePrompt {
        title: "Close this window?".into(),
        detail: format!(
            "This window shows the session work. Detach leaves the session running. To come \
             back, run {} attach -t work, or choose Sessions\u{2026} in the new-tab menu. \
             Close ends the session and every program in it.",
            crabitty_brand::BINARY_NAME
        ),
        detach: "Detach".into(),
        close: "Close".into(),
        close_all: Some("Close all".into()),
        no_detach: None,
        remember: "Do not ask again".into(),
        others: Some(SessionList::Listed(vec![
            SessionLine {
                name: "build".into(),
                runs: "cargo".into(),
                place: "detached".into(),
            },
            SessionLine {
                name: "notes".into(),
                runs: "nothing is running".into(),
                place: "open in another window".into(),
            },
        ])),
        difference_label: "What is the difference?".into(),
        difference: "Detach keeps the session and its programs running in the background, and \
                     you can come back to it through the overview. Close ends this session and \
                     its programs. Close all ends every session and closes every window."
            .into(),
        name: None,
        name_label: "Session name".into(),
        name_rule: "A session name is 1 to 64 letters, digits, '.', '_' or '-'.".into(),
    }
}

/// The question of an ordinary window closed by itself: Detach asks for
/// the session's name.
fn plain_prompt() -> ClosePrompt {
    ClosePrompt {
        detail: "A program is still running in this window. Detach keeps this window's \
                 programs running in a session with the name below."
            .into(),
        others: Some(SessionList::Listed(Vec::new())),
        name: Some("projects".into()),
        ..session_prompt()
    }
}

/// The question where there is no Detach.
fn no_detach_prompt() -> ClosePrompt {
    ClosePrompt {
        detail: "Close ends the programs.".into(),
        no_detach: Some("This window cannot be detached: it runs as administrator.".into()),
        others: None,
        ..session_prompt()
    }
}

fn close_all_prompt(count: Option<usize>) -> CloseAllPrompt {
    CloseAllPrompt {
        title: "End all sessions?".into(),
        detail: "Every session ends with the programs that run in it, and every window of this \
                 program closes."
            .into(),
        ending: match count {
            Some(_) => SessionList::Listed(vec![SessionLine {
                name: "work".into(),
                runs: "vim".into(),
                place: "open here".into(),
            }]),
            None => SessionList::Looking,
        },
        kept: vec!["Sessions on other computers that no window here shows are not touched.".into()],
        count,
        tick: "I understand that 2 sessions and what runs in them will end".into(),
        accept: "End all 2 sessions".into(),
        cancel: "Cancel".into(),
    }
}

// ------------------------------------------------------- 1. close question

/// The close question of a session window with nothing stored: its three
/// answers, Cancel, the tick box, the list of the other sessions; the name
/// dialog of an ordinary window; the question without Detach; and the way
/// out when nothing answers.
#[test]
fn the_close_question_is_shown_and_answered() {
    let Some(_ctx) = comctl6("close question") else {
        return;
    };
    let Some((_class, win)) = owner("ShellTest.CloseQuestion") else {
        return;
    };
    let hwnd = win.hwnd;
    let _dog = Watchdog::start("the close question", hwnd, DIALOG_LIMIT);
    let prompt = session_prompt();

    // Cancel: nothing is chosen, nothing kept.
    script::answer(Answer {
        button: CANCEL,
        ..Answer::default()
    });
    let a = dialogs::ask_close(hwnd, TITLE, &prompt);
    let s = one_shown("close question, Cancel");
    say("close question, Cancel: answer", format!("{a:?}"));
    assert_eq!(a.choice, CloseChoice::Cancel);
    assert!(!a.remember);
    assert_eq!(s.window_title, TITLE);
    assert_eq!(s.default_button, DETACH_ID, "Detach is the default");
    assert_eq!(
        s.expanded,
        "build: cargo, detached\nnotes: nothing is running, open in another window"
    );
    if buttons_found("close question", &s) {
        for (text, id) in [
            ("Detach", DETACH_ID),
            ("Close", CLOSE_ID),
            ("Close all", CLOSE_ALL_ID),
        ] {
            let b = button(&s.buttons, text)
                .unwrap_or_else(|| panic!("no button {text:?} in {}", show_buttons(&s.buttons)));
            assert!(b.enabled, "{text} takes input");
            say(
                &format!("close question: id of {text}"),
                format!("{} (asked {id})", b.id),
            );
        }
        assert!(
            button(&s.buttons, "Cancel").is_some(),
            "Cancel is shown: {}",
            show_buttons(&s.buttons)
        );
        // The tick box is not a button window of its own in a task
        // dialog (a run showed the four buttons and no more): that it is
        // there and works is checked below by the answers it changes.
        say(
            "close question: the tick box among the button windows",
            button(&s.buttons, "Do not ask again").is_some(),
        );
    }

    // Close with the tick: kept.
    script::answer(Answer {
        button: CLOSE_ID,
        tick: true,
        ..Answer::default()
    });
    let a = dialogs::ask_close(hwnd, TITLE, &prompt);
    one_shown("close question, Close ticked");
    say("close question, Close ticked: answer", format!("{a:?}"));
    assert_eq!(a.choice, CloseChoice::Close);
    assert!(a.remember, "the tick keeps Close");

    // Detach without the tick; a session window has no name field.
    script::answer(Answer {
        button: DETACH_ID,
        ..Answer::default()
    });
    let a = dialogs::ask_close(hwnd, TITLE, &prompt);
    one_shown("close question, Detach");
    say("close question, Detach: answer", format!("{a:?}"));
    assert_eq!(a.choice, CloseChoice::Detach);
    assert!(!a.remember);
    assert_eq!(a.name, None);

    // Close all with the tick: never kept.
    script::answer(Answer {
        button: CLOSE_ALL_ID,
        tick: true,
        ..Answer::default()
    });
    let a = dialogs::ask_close(hwnd, TITLE, &prompt);
    one_shown("close question, Close all ticked");
    say("close question, Close all ticked: answer", format!("{a:?}"));
    assert_eq!(a.choice, CloseChoice::CloseAll);
    assert!(!a.remember, "Close all is never kept");

    // An ordinary window: Detach, then the name dialog. A name that
    // breaks the rule keeps OK greyed and shows the rule; a good one is
    // returned.
    let plain = plain_prompt();
    script::answer(Answer {
        button: DETACH_ID,
        ..Answer::default()
    });
    script::answer(Answer {
        button: 1,
        texts: vec!["bad name!".into(), "work-1".into()],
        ..Answer::default()
    });
    let a = dialogs::ask_close(hwnd, TITLE, &plain);
    let mut shown = script::take_shown();
    assert_eq!(shown.len(), 2, "the question, then the name dialog");
    report("plain window, Detach", &shown[0]);
    report("name dialog", &shown[1]);
    say("plain window, Detach with a name: answer", format!("{a:?}"));
    let name = shown.remove(1);
    assert_eq!(name.kind, "name");
    assert_eq!(
        name.start, "projects",
        "the field starts with the proposed name"
    );
    assert!(
        name.statics
            .iter()
            .any(|(t, shows)| t == "Session name" && *shows),
        "the field's label shows: {:?}",
        name.statics
    );
    assert_eq!(
        name.fields,
        vec![
            ("bad name!".to_owned(), false, true),
            ("work-1".to_owned(), true, false)
        ],
        "OK and the rule follow the name"
    );
    assert_eq!(a.choice, CloseChoice::Detach);
    assert_eq!(a.name.as_deref(), Some("work-1"));

    // The name dialog cancelled: the whole question is.
    script::answer(Answer {
        button: DETACH_ID,
        ..Answer::default()
    });
    script::answer(Answer {
        button: CANCEL,
        ..Answer::default()
    });
    let a = dialogs::ask_close(hwnd, TITLE, &plain);
    let shown = script::take_shown();
    say("plain window, name cancelled: answer", format!("{a:?}"));
    say("plain window, name cancelled: dialogs", shown.len());
    assert_eq!(a.choice, CloseChoice::Cancel);

    // No Detach: the reason is the content's first line, Cancel the
    // default, no Detach button.
    script::answer(Answer {
        button: CLOSE_ID,
        ..Answer::default()
    });
    let a = dialogs::ask_close(hwnd, TITLE, &no_detach_prompt());
    let s = one_shown("question without Detach");
    say("question without Detach: answer", format!("{a:?}"));
    assert_eq!(a.choice, CloseChoice::Close);
    assert_eq!(s.default_button, CANCEL);
    assert!(s.content.starts_with("This window cannot be detached"));
    assert!(
        button(&s.buttons, "Detach").is_none(),
        "{}",
        show_buttons(&s.buttons)
    );
    let _ = buttons_found("question without Detach", &s);

    // Nothing answers: the script cancels it (the program never queues
    // answers; this is the tests' way out before the watchdog's).
    let a = dialogs::ask_close(hwnd, TITLE, &prompt);
    let s = one_shown("close question, no answer");
    assert_eq!(s.pressed, None);
    assert_eq!(a.choice, CloseChoice::Cancel);
    assert_eq!(script::unused(), 0);
    sys::destroy(hwnd);
}

// ------------------------------------------------------------ 2. Close all

/// The confirmation of Close all: Cancel is the default, the end button
/// is disabled until the tick is set, and only a ticked, confirmed answer
/// ends anything; without the list (count unknown) it stays disabled.
#[test]
fn the_confirmation_of_close_all_needs_the_tick() {
    let Some(_ctx) = comctl6("close all") else {
        return;
    };
    let Some((_class, win)) = owner("ShellTest.CloseAll") else {
        return;
    };
    let hwnd = win.hwnd;
    let _dog = Watchdog::start("the confirmation of Close all", hwnd, DIALOG_LIMIT);
    let prompt = close_all_prompt(Some(2));

    script::answer(Answer {
        button: CANCEL,
        ..Answer::default()
    });
    let yes = dialogs::ask_close_all(hwnd, TITLE, &prompt);
    let s = one_shown("close all, Cancel");
    assert!(!yes);
    assert_eq!(s.default_button, CANCEL, "Cancel is the default");
    assert_eq!(s.content, prompt.body());
    let read_back = buttons_found("close all", &s);
    if read_back {
        let end = button(&s.buttons, "End all 2 sessions")
            .unwrap_or_else(|| panic!("no end button in {}", show_buttons(&s.buttons)));
        say(
            "close all: id of the end button",
            format!("{} (asked {CLOSE_ALL_ID})", end.id),
        );
        assert!(!end.enabled, "the end button starts disabled");
        // As in the close question: the tick box is not a button window;
        // the end button it enables is read back below.
        say(
            "close all: the tick box among the button windows",
            button(&s.buttons, &prompt.tick).is_some(),
        );
    }

    // The end button pressed without the tick ends nothing.
    script::answer(Answer {
        button: CLOSE_ALL_ID,
        ..Answer::default()
    });
    let yes = dialogs::ask_close_all(hwnd, TITLE, &prompt);
    let s = one_shown("close all, end without the tick");
    say(
        "close all, end without the tick: the disabled button closed the dialog",
        !s.still_open,
    );
    assert!(!yes, "nothing ends without the tick");

    // Ticked and confirmed.
    script::answer(Answer {
        button: CLOSE_ALL_ID,
        tick: true,
        ..Answer::default()
    });
    let yes = dialogs::ask_close_all(hwnd, TITLE, &prompt);
    let s = one_shown("close all, ticked and ended");
    if read_back {
        assert!(
            button(&s.after_tick, "End all 2 sessions").is_some_and(|b| b.enabled),
            "the tick enables the end button: {}",
            show_buttons(&s.after_tick)
        );
    }
    assert!(yes, "ticked and confirmed ends everything");

    // The list not known yet: the tick does not enable it.
    script::answer(Answer {
        button: CLOSE_ALL_ID,
        tick: true,
        ..Answer::default()
    });
    let looking = close_all_prompt(None);
    let yes = dialogs::ask_close_all(hwnd, TITLE, &looking);
    let s = one_shown("close all, list not known");
    if read_back {
        assert!(
            button(&s.after_tick, "End all 2 sessions").is_some_and(|b| !b.enabled),
            "without the list the end button stays disabled: {}",
            show_buttons(&s.after_tick)
        );
    }
    assert!(!yes);
    sys::destroy(hwnd);
}

/// `session_end_all` on a window of the core with no session daemon
/// connected: the core asks the confirmation (the prompt is the core's),
/// the Windows dialog shows it and is answered, and the core's answer path
/// runs: Cancel ends nothing, ticked and confirmed closes every window
/// (`Host::close_all_windows`, which the Windows shell turns into
/// `AppEvent::CloseAllForEndAll`).
#[test]
fn end_all_sessions_from_the_action_asks_and_closes_every_window() {
    let _lock = CONNECTOR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    crabitty_core::instance::set_session_connector(None);
    let Some(_ctx) = comctl6("end all from the action") else {
        return;
    };
    let Some((_class, win)) = owner("ShellTest.EndAllAction") else {
        return;
    };
    let hwnd = win.hwnd;
    let _dog = Watchdog::start("Close all from the action", hwnd, DIALOG_LIMIT);
    let Some(mut live) = Live::spawn(crabitty_config::Config::default(), "end all") else {
        return;
    };
    let action = crabitty_config::ActionRef::parse("session_end_all").expect("action");

    for (step, answer) in [
        (
            "Cancel",
            Answer {
                button: CANCEL,
                ..Answer::default()
            },
        ),
        (
            "ticked and ended",
            Answer {
                button: CLOSE_ALL_ID,
                tick: true,
                ..Answer::default()
            },
        ),
    ] {
        let _ = live.window.perform(&mut live.host, &action);
        live.settle();
        let Some((id, prompt)) = live.host.close_all.take() else {
            panic!(
                "{step}: the core asked no confirmation; banner {:?}",
                live.window.banner()
            );
        };
        say(
            &format!("end all, {step}: core prompt count"),
            format!("{:?}", prompt.count),
        );
        script::answer(answer);
        let yes = dialogs::ask_close_all(hwnd, TITLE, &prompt);
        let s = one_shown(&format!("end all from the action, {step}"));
        assert_eq!(s.main, prompt.title);
        live.window.answer_close_all(&mut live.host, id, yes);
        live.settle();
        say(
            &format!("end all, {step}: windows asked to close"),
            live.host.close_all_windows,
        );
        say(
            &format!("end all, {step}: this window closed itself"),
            live.host.closed,
        );
        if step == "Cancel" {
            assert!(!yes);
            assert_eq!(live.host.close_all_windows, 0, "Cancel closes nothing");
        } else {
            assert_eq!(yes, prompt.may_accept(true));
            assert_eq!(
                live.host.close_all_windows,
                usize::from(yes),
                "a confirmed Close all closes every window"
            );
        }
    }
    sys::destroy(hwnd);
}

// ------------------------------------------------------------- 3. help

fn process_with(dir: &std::path::Path, text: &str) -> (crabitty_core::instance::Instance, PathBuf) {
    let file = dir.join("config.toml");
    std::fs::write(&file, text).expect("config written");
    let sources = crabitty_config::Sources {
        system: None,
        user: Some(file.clone()),
        overrides: Vec::new(),
        prefers_dark: None,
    };
    let loaded = crabitty_config::load(&sources).expect("test config loads");
    let instance = crabitty_core::instance::Instance::new();
    instance.process_state().config().know_sources(&sources);
    instance
        .process_state()
        .config()
        .know_config(&loaded.config);
    (instance, file)
}

fn normalised(s: &str) -> String {
    s.replace("\r\n", "\n")
}

/// The help window: its parts, the key sheet made from the keymap, the
/// filter, a part asked for by name, and closing it with Escape (through
/// the message loop's first look) and with its Close button. A key typed
/// into its filter is translated (`needs_translate`), so it types.
#[test]
fn the_help_window_lists_filters_and_closes() {
    let dir = scratch("help");
    let (instance, _file) = process_with(&dir, "");
    let process = instance.process_state().clone();
    help::open(&process, None);
    let Some(p) = help::probe() else {
        return skip("help window", "window creation refused");
    };
    let model = p.model.clone();
    let parts = p.parts.map(testing::list_items).unwrap_or_default();
    say("help: parts", parts.join(" | "));
    let titles: Vec<String> = model.parts().iter().map(|x| x.title.to_owned()).collect();
    assert_eq!(parts, titles);
    let text = normalised(&p.text.map(ui::text).unwrap_or_default());
    say("help: key sheet lines", text.lines().count());
    say(
        "help: key sheet first lines",
        text.lines().take(6).collect::<Vec<_>>().join(" | "),
    );
    assert!(text.starts_with(crabitty_core::help::KEYS_TITLE));
    let keys = crabitty_core::settings::keys::KeysModel::for_process(&process).expect("keys");
    let row = keys
        .find(
            crabitty_core::settings::keys::KeyList::Window,
            "open_settings",
        )
        .and_then(|i| keys.row_at(i))
        .expect("open_settings in the key list");
    let key = row
        .keys
        .first()
        .map(|k| k.label.clone())
        .unwrap_or_default();
    say("help: Settings row", format!("{} {key}", row.title));
    assert!(text.contains(&row.title), "the sheet names {}", row.title);
    assert!(
        !key.is_empty() && text.contains(&key),
        "the sheet shows {key}"
    );

    // A key for the filter field is translated; one for a top-level
    // window (a terminal window's) is not.
    let filter = p.filter.expect("filter field");
    let key_msg = |hwnd: HWND| MSG {
        hwnd,
        message: WM_KEYDOWN,
        wParam: WPARAM(0x41),
        ..MSG::default()
    };
    assert!(super::needs_translate(&key_msg(filter)), "the filter types");
    assert!(!super::needs_translate(&key_msg(p.hwnd)));

    // The filter narrows the sheet.
    ui::set_text(filter, "settings");
    let narrowed = normalised(&p.text.map(ui::text).unwrap_or_default());
    say("help: lines for \"settings\"", narrowed.lines().count());
    say(
        "help: sheet for \"settings\"",
        narrowed.lines().take(8).collect::<Vec<_>>().join(" | "),
    );
    assert!(narrowed.lines().count() < text.lines().count());
    assert!(narrowed.contains(&row.title));

    // Escape in the filter field does not close; in the text it does.
    let esc = |hwnd: HWND| MSG {
        hwnd,
        message: WM_KEYDOWN,
        wParam: WPARAM(0x1B),
        ..MSG::default()
    };
    assert!(!help::take_key(&esc(filter)), "Escape in the filter stays");
    let text_view = p.text.expect("text");
    assert!(help::take_key(&esc(text_view)), "Escape in the text closes");
    testing::pump(Duration::from_millis(300));
    say("help: open after Escape", sys::is_window(p.hwnd));
    assert!(!sys::is_window(p.hwnd), "Escape closed the window");
    assert!(!help::state_open(), "the state knows it is closed");

    // A part by name, then the Close button.
    help::open(&process, Some("closing"));
    let p = help::probe().expect("help opens again");
    let at = p.parts.and_then(ui::list_selected);
    say("help: part selected for \"closing\"", format!("{at:?}"));
    assert_eq!(at, model.part_index("closing"));
    let close = p.close.expect("Close button");
    say("help: Close button", ui::text(close));
    testing::command(p.hwnd, help::ID_CLOSE, BN_CLICKED, close);
    testing::pump(Duration::from_millis(100));
    say("help: open after Close", sys::is_window(p.hwnd));
    assert!(!sys::is_window(p.hwnd), "Close closed the window");
    assert!(
        !help::state_open(),
        "the window's WM_DESTROY ran after Close (not lost to a borrowed state)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------- 4. settings

fn settings_input(
    instance: &crabitty_core::instance::Instance,
    file: &std::path::Path,
) -> settings::Input {
    settings::Input {
        model: instance.settings_model(),
        user_config: Some(file.to_path_buf()),
        themes: Vec::new(),
        process: instance.process_state().clone(),
        admin: std::rc::Rc::new(RefCell::new(
            Box::new(crabitty_plugin_ui::MemoryAdmin::default())
                as Box<dyn crabitty_plugin_ui::PluginAdmin>,
        )),
        disabled: Vec::new(),
    }
}

/// Selects the settings page that holds row `path`, through the page list.
fn select_page(
    w: &sys::Window<settings::Settings>,
    model: &crabitty_core::settings::SettingsModel,
    path: &str,
) {
    let page = model.row(path).map(|r| r.page).expect("row in the model");
    let (at, list) = w
        .with(|s, _| (s.page_of(page), s.page_list()))
        .expect("state");
    let (at, list) = (at.expect("page in the list"), list.expect("page list"));
    testing::send(list, LB_SETCURSEL, at, 0);
    testing::command(w.hwnd, settings::ID_PAGES, LBN_SELCHANGE, list);
}

/// The settings window's key-binding list and status bar list: the list
/// of actions with their keys and buttons, "Type it…" (its dialog answered
/// by the script) and "Add a key" (a key press delivered to the window)
/// each write `[keybinds]` in the test's own config file, a second window
/// opened on that file lists both keys, and "Remove" on the status bar's
/// left list writes the shorter list.
#[test]
fn settings_key_lists_and_status_bar_lists_write_the_file() {
    let dir = scratch("settings");
    let (instance, file) = process_with(&dir, "");
    let input = settings_input(&instance, &file);
    let model = input.model.clone();
    sys::ui::init_controls();
    let class = match settings::register() {
        Ok(c) => c,
        Err(e) => return skip("settings window", e),
    };
    let Some(w) = settings::open(&class, input) else {
        return skip("settings window", "window creation refused");
    };
    let hwnd = w.hwnd;
    let _dog = Watchdog::start("the settings window's questions", hwnd, DIALOG_LIMIT);

    // The key bindings page.
    select_page(&w, &model, "keybinds");
    let shown = w.with(|s, _| s.key_rows_shown()).unwrap_or(0);
    let row = w
        .with(|s, _| s.key_row_texts("new_window"))
        .unwrap_or_default();
    say("settings: actions in the key list", shown);
    say("settings: New Window row", row.join(" | "));
    assert!(shown > 10, "the key list holds the actions");
    let words = crabitty_core::settings::keys::RECORD_LABEL;
    assert!(row.iter().any(|t| t == words), "\"{words}\" in {row:?}");
    let type_it = format!("{}\u{2026}", crabitty_core::settings::keys::TYPE_IT_LABEL);
    assert!(row.contains(&type_it), "\"{type_it}\" in {row:?}");
    let reset = crabitty_core::settings::keys::RESET_LABEL;
    assert!(row.iter().any(|t| t == reset), "\"{reset}\" in {row:?}");
    assert!(
        row.iter()
            .any(|t| t.to_ascii_lowercase().starts_with("ctrl+shift+n")),
        "the default key shows: {row:?}"
    );

    // "Type it…": the dialog takes a key, the file holds it.
    let id = w
        .with(|s, _| s.key_control("type", "new_window"))
        .flatten()
        .expect("Type it button");
    let ctl = testing::child_by_id(hwnd, id).expect("Type it control");
    script::answer(Answer {
        button: 1,
        texts: vec!["ctrl+shift+f10".into()],
        ..Answer::default()
    });
    testing::command(hwnd, id, BN_CLICKED, ctl);
    let s = one_shown("settings, Type it");
    assert_eq!(s.kind, "text");
    let status = w.with(|s, _| s.status_text()).unwrap_or_default();
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    say("settings: status after Type it", &status);
    say("settings: config after Type it", text.replace('\n', " | "));
    assert_eq!(status, "Saved");
    assert!(text.contains("[keybinds]"));
    assert!(
        text.lines()
            .any(|l| l.to_ascii_lowercase().contains("ctrl+shift+f10") && l.contains("new_window")),
        "[keybinds] holds the typed key"
    );

    // "Add a key", then Ctrl+Shift+F9 pressed in the window.
    testing::pump(Duration::from_millis(300));
    let id = w
        .with(|s, _| s.key_control("record", "new_window"))
        .flatten()
        .expect("Add a key button");
    let ctl = testing::child_by_id(hwnd, id).expect("Add a key control");
    testing::command(hwnd, id, BN_CLICKED, ctl);
    testing::pump(Duration::from_millis(300));
    let recording = w.with(|s, _| s.recording()).unwrap_or(false);
    say("settings: recording after Add a key", recording);
    assert!(recording);
    // VK_SHIFT, VK_CONTROL, VK_LSHIFT, VK_LCONTROL held; F9 (scan code
    // 0x43) pressed.
    let held = testing::hold_keys(&[0x10, 0x11, 0xA0, 0xA2]);
    say("settings: keyboard state set", held);
    testing::send(hwnd, WM_KEYDOWN, 0x78, 1 | (0x43 << 16));
    testing::hold_keys(&[]);
    testing::pump(Duration::from_millis(300));
    let recording = w.with(|s, _| s.recording()).unwrap_or(true);
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    say("settings: recording after the key", recording);
    say(
        "settings: config after Add a key",
        text.replace('\n', " | "),
    );
    assert!(!recording);
    assert!(
        text.lines()
            .any(|l| l.to_ascii_lowercase().contains("ctrl+shift+f9") && l.contains("new_window")),
        "[keybinds] holds the recorded key"
    );
    assert_eq!(script::take_shown().len(), 0, "no question was asked");

    // The status bar page: the left list, Remove on its first item.
    select_page(&w, &model, "status_bar.left");
    let rows = w
        .with(|s, _| s.ordered_rows("status_bar.left"))
        .unwrap_or_default();
    say(
        "settings: status bar left list",
        rows.iter()
            .map(|(t, on, _)| format!("{t} {on:?}"))
            .collect::<Vec<_>>()
            .join(" | "),
    );
    let before = model
        .row("status_bar.left")
        .map(|r| r.ordered_items())
        .unwrap_or_default();
    assert_eq!(
        rows.iter().map(|(t, _, _)| t.clone()).collect::<Vec<_>>(),
        before
    );
    assert!(!rows.is_empty(), "the left list has items");
    assert!(!rows[0].1[0], "Up is greyed for the first item");
    assert!(rows[0].1[2], "Remove takes input");
    let remove = rows[0].2[2];
    let ctl = testing::child_by_id(hwnd, remove).expect("Remove control");
    testing::command(hwnd, remove, BN_CLICKED, ctl);
    let (again, file2) = {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        say("settings: config after Remove", text.replace('\n', " | "));
        process_with(&scratch("settings-reread"), &text)
    };
    let after = again
        .settings_model()
        .row("status_bar.left")
        .map(|r| r.ordered_items())
        .unwrap_or_default();
    say("settings: left list read back", after.join(", "));
    assert_eq!(after, before[1..].to_vec(), "the first item is gone");
    sys::destroy(hwnd);
    testing::pump(Duration::from_millis(100));

    // A window opened on the file as written lists both keys.
    let Some(w2) = settings::open(&class, settings_input(&again, &file2)) else {
        return skip("second settings window", "window creation refused");
    };
    select_page(&w2, &model, "keybinds");
    let row = w2
        .with(|s, _| s.key_row_texts("new_window"))
        .unwrap_or_default();
    say("settings: New Window row read back", row.join(" | "));
    let lower: Vec<String> = row.iter().map(|t| t.to_ascii_lowercase()).collect();
    assert!(
        lower.iter().any(|t| t.starts_with("ctrl+shift+f10")),
        "{row:?}"
    );
    assert!(
        lower.iter().any(|t| t.starts_with("ctrl+shift+f9")),
        "{row:?}"
    );
    sys::destroy(w2.hwnd);
    testing::pump(Duration::from_millis(100));
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------- a window of the core, headless

#[derive(Default)]
struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

/// What the core asked of the shell.
#[derive(Default)]
struct TestHost {
    menus: Vec<Vec<MenuItem>>,
    close_all: Option<(PromptId, CloseAllPrompt)>,
    close_all_windows: usize,
    closed: bool,
}

impl Host for TestHost {
    fn request_redraw(&mut self) {}
    fn schedule_wake(&mut self, _at: Instant) {}
    fn set_title(&mut self, _title: &str) {}
    fn bell(&mut self) {}
    fn set_clipboard(&mut self, _kind: ClipboardKind, _text: String) {}
    fn read_clipboard(&mut self, _kind: ClipboardKind, _token: ClipboardToken) {}
    fn ask_clipboard_read(&mut self, _id: PromptId) {}
    fn set_pointer(&mut self, _shape: PointerShape) {}
    fn set_ime_cursor_area(&mut self, _rect: [u32; 4]) {}
    fn request_surface_size(&mut self, _width: u32, _height: u32) {}
    fn set_decorations(&mut self, _visible: bool) {}
    fn close(&mut self, _status: Option<ExitStatus>) {
        self.closed = true;
    }
    fn show_menu(&mut self, items: &[MenuItem], _x: f64, _y: f64) {
        self.menus.push(items.to_vec());
    }
    fn show_menu_tipped(&mut self, items: &[MenuItem], _tips: &[Option<String>], _x: f64, _y: f64) {
        self.menus.push(items.to_vec());
    }
    // As the Windows shell: a task dialog cannot change while open.
    fn updates_open_dialogs(&self) -> bool {
        false
    }
    fn ask_close_all(&mut self, id: PromptId, prompt: &CloseAllPrompt) -> bool {
        self.close_all = Some((id, prompt.clone()));
        true
    }
    fn close_all_windows(&mut self) -> bool {
        self.close_all_windows += 1;
        true
    }
}

/// A window of the core over `cmd.exe` in a real ConPTY, with the
/// generated test font, its caption drawn as on Windows.
struct Live {
    window: TerminalWindow,
    host: TestHost,
}

impl Live {
    fn spawn(mut cfg: crabitty_config::Config, what: &str) -> Option<Self> {
        cfg.font.family = vec!["TestMono".into()];
        cfg.font.size = 12.0;
        cfg.cursor.blink = false;
        let launch = LaunchOptions {
            command: vec!["cmd.exe".into()],
            ..LaunchOptions::default()
        };
        let size = Size::new(80, 24);
        let opts = PaneOptions {
            command: crabitty_core::env::child_command(&cfg.shell, &launch, &[]),
            size: WinSize {
                cols: 80,
                rows: 24,
                pixel_width: 0,
                pixel_height: 0,
            },
            engine: crabitty_core::apply::engine_config(&cfg, size),
        };
        let waker: Arc<dyn Waker> = Arc::new(NoWake);
        let pane = match Pane::spawn_local(opts, waker) {
            Ok(p) => p,
            Err(e) => {
                skip(what, format!("no ConPTY pane: {e}"));
                return None;
            }
        };
        let fc = crabitty_text::FontConfig {
            families: vec!["TestMono".into()],
            size_pt: 12.0,
            hinting: crabitty_text::Hinting::None,
            ..crabitty_text::FontConfig::default()
        };
        let fonts = crabitty_text::FontSystem::new(
            &fc,
            crabitty_text::Scale(1.0),
            Some(&crabitty_text::test_fonts::mono_record()),
        )
        .expect("test font loads");
        let surface = SurfaceSize {
            width: 900,
            height: 600,
            scale: crabitty_text::Scale(1.0),
        };
        let renderer = Renderer::new(fonts, crabitty_core::apply::render_options(&cfg), surface);
        let mut window = TerminalWindow::new(cfg, pane, renderer);
        window.disable_discovery();
        let mut host = TestHost::default();
        window.set_caption_mode(&mut host, CaptionMode::Drawn);
        let mut live = Self { window, host };
        live.settle();
        Some(live)
    }

    /// A few turns of the core's loop.
    fn settle(&mut self) {
        for _ in 0..5 {
            self.window.on_wake(&mut self.host, Instant::now());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The first point where the core's hit test says `want`, row by row
    /// (every 2 pixels down, every 3 across) from the top, or from the
    /// bottom with `up`.
    fn find(&self, up: bool, want: impl Fn(ChromeHit) -> bool) -> Option<(f64, f64)> {
        let g = self.window.geometry();
        let (w, h) = (g.surface.width, g.surface.height);
        let rows: Vec<u32> = if up {
            (0..h).rev().step_by(2).collect()
        } else {
            (0..h).step_by(2).collect()
        };
        rows.into_iter().find_map(|y| {
            (0..w).step_by(3).find_map(|x| {
                let (x, y) = (f64::from(x), f64::from(y));
                want(self.window.chrome_hit(x, y)).then_some((x, y))
            })
        })
    }

    fn click(&mut self, button: MouseButton, x: f64, y: f64, release: bool) {
        let mut kinds = vec![MouseInputKind::Press(button)];
        if release {
            kinds.push(MouseInputKind::Release(button));
        }
        for kind in kinds {
            self.window.handle_input(
                &mut self.host,
                InputEvent::Mouse(MouseInput {
                    kind,
                    x,
                    y,
                    mods: Modifiers::NONE,
                    clicks: 1,
                }),
            );
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.window.shutdown();
    }
}

fn labels(items: &[MenuItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(|i| match i {
            MenuItem::Action { label, .. } => Some(label.clone()),
            MenuItem::Separator => None,
        })
        .collect()
}

// ------------------------------------------------- 5. the status bar

/// `[status_bar] show = "bottom"`: the window still lays out (one row
/// fewer than without the bar), the bar is found at the bottom by the
/// core's hit test, and the caption's mapping gives it to the client
/// (`HTCLIENT`, so a click reaches the core) while the strip's empty part
/// stays the caption.
#[test]
fn the_status_bar_takes_a_row_and_is_client_area() {
    let Some(plain) = Live::spawn(crabitty_config::Config::default(), "status bar") else {
        return;
    };
    let mut cfg = crabitty_config::Config::default();
    cfg.status_bar.show = crabitty_config::model::BarShow::Bottom;
    let Some(barred) = Live::spawn(cfg, "status bar") else {
        return;
    };
    let (a, b) = (plain.window.geometry(), barred.window.geometry());
    say(
        "status bar: grid without the bar",
        format!("{}x{} at {:?}", a.grid.cols, a.grid.rows, a.origin),
    );
    say(
        "status bar: grid with the bar at the bottom",
        format!("{}x{} at {:?}", b.grid.cols, b.grid.rows, b.origin),
    );
    assert_eq!(a.grid.cols, b.grid.cols);
    assert!(
        b.grid.rows < a.grid.rows,
        "the bar takes room from the grid"
    );
    let bar = barred.find(true, |h| matches!(h, ChromeHit::Bar(_)));
    say("status bar: first point of the bar", format!("{bar:?}"));
    let (x, y) = bar.expect("the bar is under the pointer somewhere");
    let grid_bottom = f64::from(b.origin.1) + f64::from(b.grid.rows) * f64::from(b.cell_height);
    assert!(
        y >= grid_bottom,
        "the bar is below the grid ({y} < {grid_bottom})"
    );
    let there = plain.window.chrome_hit(x, y);
    say(
        "status bar: the same point without the bar",
        format!("{there:?}"),
    );
    assert!(!matches!(there, ChromeHit::Bar(_)));
    let width = b.surface.width as i32;
    let band = barred.window.strip_layout().resize_band as i32;
    let code = caption::nc_hit(ht::CLIENT, x as i32, y as i32, width, band, || {
        barred.window.chrome_hit(x, y)
    });
    say("status bar: hit-test code of the bar", code);
    assert_eq!(code, ht::CLIENT);
    if let Some((dx, dy)) = barred.find(false, |h| h == ChromeHit::Drag) {
        let code = caption::nc_hit(ht::CLIENT, dx as i32, dy as i32, width, band, || {
            barred.window.chrome_hit(dx, dy)
        });
        say("status bar: hit-test code of the strip's empty part", code);
        assert_eq!(code, ht::CAPTION);
    }
}

// ------------------------------------------------------------ 6. menus

/// The right-click menu holds "Overview…", "Help…" and "End All
/// Sessions…" (with a session connector installed, as the Windows shell
/// installs it), read back from the menu Windows builds and mapped back to
/// their actions; the window label's menu is read too.
#[test]
fn the_menus_hold_overview_help_and_end_all() {
    let _lock = CONNECTOR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    super::connector::install(&LaunchOptions::default());
    let result = std::panic::catch_unwind(|| {
        let Some(mut live) = Live::spawn(crabitty_config::Config::default(), "menus") else {
            return;
        };
        let g = live.window.geometry();
        let (x, y) = (
            f64::from(g.origin.0) + f64::from(g.cell_width) * 3.0,
            f64::from(g.origin.1) + f64::from(g.cell_height) * 2.0,
        );
        live.click(MouseButton::Right, x, y, true);
        let items = live.host.menus.last().cloned().expect("a right-click menu");
        say("menus: right-click menu", labels(&items).join(" | "));
        let menu = PopupMenu::build(&items);
        let built = dialogs::built_menu(&menu);
        say(
            "menus: built right-click menu",
            built
                .iter()
                .map(|(id, t, grey, sep)| {
                    if *sep {
                        "-".to_owned()
                    } else {
                        format!(
                            "{id}:{}{}",
                            t.replace('\t', " / "),
                            if *grey { " (grey)" } else { "" }
                        )
                    }
                })
                .collect::<Vec<_>>()
                .join(" | "),
        );
        let items_in_menu = menu
            .entries
            .iter()
            .filter(|e| matches!(e, Entry::Item { .. }))
            .count();
        assert_eq!(built.iter().filter(|e| !e.3).count(), items_in_menu);
        for (label, action) in [
            ("Overview\u{2026}", "open_overview"),
            ("Help\u{2026}", "open_help"),
            ("End All Sessions\u{2026}", "session_end_all"),
        ] {
            let (id, text, grey, _) = built
                .iter()
                .find(|(_, t, _, sep)| !sep && t.split('\t').next() == Some(label))
                .unwrap_or_else(|| panic!("{label} is not in the built menu"))
                .clone();
            assert!(!grey, "{label} can be chosen");
            let got = menu.action_for(id).map(|a| a.as_str().to_owned());
            say(
                &format!("menus: {label}"),
                format!("id {id}, text {text:?}, runs {got:?}"),
            );
            assert_eq!(got.as_deref(), Some(action));
        }

        // The window's label (the first status item of the strip); a
        // label with an empty name has no room to click.
        let at = live.find(false, |h| h == ChromeHit::Status(0));
        say("menus: the window's label at", format!("{at:?}"));
        let Some((lx, ly)) = at else {
            say(
                "menus: the window label's menu",
                "not reached: no label in the strip",
            );
            return;
        };
        let before = live.host.menus.len();
        live.click(MouseButton::Left, lx, ly, true);
        assert_eq!(live.host.menus.len(), before + 1, "the label opens a menu");
        let label_menu = live.host.menus.last().cloned().unwrap_or_default();
        let names = labels(&label_menu);
        say("menus: the window label's menu", names.join(" | "));
        assert!(names.iter().any(|l| l == "Overview\u{2026}"));
        say(
            "menus: Help and End All Sessions in the label's menu",
            format!(
                "{} {}",
                names.iter().any(|l| l == "Help\u{2026}"),
                names.iter().any(|l| l == "End All Sessions\u{2026}")
            ),
        );
    });
    crabitty_core::instance::set_session_connector(None);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}
