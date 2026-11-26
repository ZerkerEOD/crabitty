//! The approval prompt's widgets (`approval_prompt`) in a real window: it
//! lies in the window's overlay above the terminal area, every label shows
//! its text as it is (no markup, no mnemonic, not selectable), the
//! program's text is exactly the escaped form the core gave, no button
//! takes the keyboard focus, the view of a long text reports its end only
//! once it was scrolled there, the confirmation is not where the allow
//! button was, and closing takes it away.
//!
//! The prompt is drawn straight through the window's host here, as the
//! core asks for it; the rules of answering are the core's and tested
//! there.

use std::rc::Rc;
use std::time::{Duration, Instant};

use crabitty_core::session::ApprovalPrompt;
use crabitty_core::session::approval::{
    Allow, ApprovalKind, ApprovalModel, ApprovalState, Control, ControlTransport, Fit, MintAsk,
    Rights, SendMode,
};
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::super::window::Shell;
use super::{Lines, Plan, patient, say, sleep, wait};

fn request(bytes: &[u8]) -> ApprovalPrompt {
    ApprovalPrompt {
        id: 1,
        control: 1,
        label: "<i>helper</i> &amp; _x".into(),
        pid: Some(4242),
        transport: ControlTransport::Local,
        token: Some("<b>ci</b>".into()),
        pane: None,
        wire_pane: Some(3),
        replay_of: Some(3),
        kind: ApprovalKind::Send {
            mode: SendMode::Raw,
        },
        bytes: bytes.to_vec(),
        may_grant: true,
        expires_ms: 0,
    }
}

/// Every widget under `w`, `w` first.
fn descendants(w: &gtk4::Widget) -> Vec<gtk4::Widget> {
    let mut out = vec![w.clone()];
    let mut child = w.first_child();
    while let Some(c) = child {
        child = c.next_sibling();
        out.extend(descendants(&c));
    }
    out
}

fn show(shell: &Rc<Shell>, model: &ApprovalModel) -> bool {
    shell
        .with_term(|_, h| h.show_approval(model))
        .unwrap_or(false)
}

fn root(shell: &Rc<Shell>) -> Option<gtk4::Box> {
    shell.approval.borrow().as_ref().map(|p| p.root.clone())
}

fn fit(shell: &Rc<Shell>) -> Option<Fit> {
    shell
        .approval
        .borrow()
        .as_ref()
        .map(|p| p.fit(&shell.overlay))
}

pub(crate) async fn scenario(shell: Rc<Shell>, _plan: Plan, lines: Lines) {
    let t0 = Instant::now();
    let mut state = ApprovalState::new(
        request(b"echo <b>bold</b> &amp; _a \x1b[31mred\xff\xe2\x80\xae\r"),
        t0,
        true,
    );
    state.view(Fit::Whole);
    let model = state.model(t0 + Duration::from_millis(600), true);
    let shown = show(&shell, &model);
    let mapped = wait(patient(5), || root(&shell).is_some_and(|r| r.is_mapped())).await;
    let Some(r) = root(&shell) else {
        say(&lines, "approval_shown", "false");
        say(&lines, "exiting", "");
        shell.window.close();
        return;
    };
    let in_overlay = r
        .parent()
        .is_some_and(|p| p == shell.overlay.clone().upcast::<gtk4::Widget>());
    let in_area = r.is_ancestor(&shell.area);
    say(
        &lines,
        "approval_shown",
        format!("{} {mapped} {in_overlay} {}", shown, !in_area),
    );

    let all = descendants(r.upcast_ref());
    let labels: Vec<gtk4::Label> = all
        .iter()
        .filter_map(|w| w.clone().downcast::<gtk4::Label>().ok())
        .collect();
    let plain = labels
        .iter()
        .all(|l| !l.uses_markup() && !l.uses_underline() && !l.is_selectable());
    say(
        &lines,
        "approval_plain",
        format!("{plain} {}", labels.len() >= 10),
    );
    // What the labels hold is exactly the core's text: markup in the
    // label and the token is only text, the bytes are escaped.
    let texts: Vec<String> = labels.iter().map(|l| l.text().to_string()).collect();
    let exact = texts.contains(&model.text)
        && texts.iter().any(|t| t.contains("<i>helper</i> &amp; _x"))
        && texts.iter().any(|t| t.contains("<b>ci</b>"))
        && model.text.contains("<b>bold</b>")
        && model.text.contains("\\x1b[31m");
    let replay = texts
        .iter()
        .any(|t| Some(t.as_str()) == model.replay.as_deref());
    say(&lines, "approval_text", format!("{exact} {replay}"));
    let buttons: Vec<gtk4::Button> = all
        .iter()
        .filter_map(|w| w.clone().downcast::<gtk4::Button>().ok())
        .collect();
    let unfocusable = buttons
        .iter()
        .all(|b| !b.is_focusable() && !b.property::<bool>("focus-on-click"));
    let focus_outside = gtk4::prelude::GtkWindowExt::focus(&shell.window)
        .is_none_or(|f| !f.is_ancestor(&r) && f != r.clone().upcast::<gtk4::Widget>());
    say(
        &lines,
        "approval_unfocusable",
        format!("{unfocusable} {focus_outside}"),
    );

    // A short text fits in full.
    let whole = wait(patient(3), || fit(&shell) == Some(Fit::Whole)).await;
    say(
        &lines,
        "approval_fit_short",
        format!("{whole} {:?}", fit(&shell)),
    );

    // A long one shows its end only once scrolled there.
    let long: Vec<u8> = (0..4000u32).map(|i| b'a' + (i % 26) as u8).collect();
    let mut long_state = ApprovalState::new(request(&long), t0, true);
    long_state.view(Fit::Whole);
    let mut long_model = long_state.model(t0, true);
    long_model.id = 2;
    show(&shell, &long_model);
    let before = wait(patient(3), || {
        fit(&shell) == Some(Fit::Part { at_end: false })
    })
    .await;
    let end = shell
        .approval
        .borrow()
        .as_ref()
        .is_some_and(|p| p.scroll_key(gdk::Key::End));
    let after = wait(patient(3), || {
        fit(&shell) == Some(Fit::Part { at_end: true })
    })
    .await;
    say(
        &lines,
        "approval_fit_long",
        format!("{before} {end} {after}"),
    );
    // What the measure saw, for a failure's message.
    let seen = shell.approval.borrow().as_ref().map(|p| {
        let a = p.scroller.vadjustment();
        format!(
            "overlay={}x{} root={:?} page={} upper={} value={} fit={:?}",
            shell.overlay.width(),
            shell.overlay.height(),
            p.root
                .compute_bounds(&shell.overlay)
                .map(|b| (b.y(), b.height())),
            a.page_size(),
            a.upper(),
            a.value(),
            p.fit(&shell.overlay)
        )
    });
    say(&lines, "approval_fit_seen", format!("{seen:?}"));

    // The confirmation lies apart from the allow button.
    let mut armed = ApprovalState::new(request(b"ls\r"), t0, true);
    armed.view(Fit::Whole);
    let at = t0 + Duration::from_millis(600);
    armed.click(Control::Choose(Allow::Once), at);
    let mut armed_model = armed.model(at + Duration::from_millis(600), true);
    armed_model.id = 3;
    show(&shell, &armed_model);
    sleep(300).await;
    let bounds =
        |name: &str| all_named(&shell, name).and_then(|w| w.compute_bounds(&shell.overlay));
    let apart = match (bounds("approval-confirm"), bounds("approval-once")) {
        (Some(c), Some(o)) => c.intersection(&o).is_none(),
        _ => false,
    };
    say(&lines, "approval_confirm_apart", apart);

    // A token request: its own text, no session choice, a button that
    // gives the token.
    let mut ask = request(
        &MintAsk {
            rights: Rights(Rights::WRITE),
            session: Some("work".into()),
            until_ms: 1_795_788_300_000,
        }
        .encode(),
    );
    ask.kind = ApprovalKind::MintToken;
    ask.label = String::new();
    ask.replay_of = None;
    ask.wire_pane = None;
    ask.may_grant = false;
    let mut mint = ApprovalState::new(ask, t0, true);
    mint.view(Fit::Whole);
    let mut mint_model = mint.model(t0 + Duration::from_millis(600), true);
    mint_model.id = 4;
    show(&shell, &mint_model);
    sleep(200).await;
    let label_of = |name: &str| {
        all_named(&shell, name)
            .and_then(|w| w.downcast::<gtk4::Button>().ok())
            .filter(|b| b.is_visible())
            .and_then(|b| b.child().and_downcast::<gtk4::Label>())
            .map(|l| l.text().to_string())
    };
    let text_ok = shell
        .approval
        .borrow()
        .as_ref()
        .is_some_and(|p| p.text.text() == mint_model.text.as_str());
    say(
        &lines,
        "approval_mint",
        format!(
            "{text_ok} {} {:?}",
            label_of("approval-session").is_none(),
            label_of("approval-once")
        ),
    );

    // Closing takes it away.
    shell.with_term(|_, h| h.close_approval());
    let gone = r.parent().is_none() && shell.approval.borrow().is_none();
    say(&lines, "approval_closed", gone);
    say(&lines, "exiting", "");
    sleep(100).await;
    glib::idle_add_local_once(move || shell.window.close());
}

/// The prompt's widget named `name`.
fn all_named(shell: &Rc<Shell>, name: &str) -> Option<gtk4::Widget> {
    let r = root(shell)?;
    descendants(r.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == name)
}
