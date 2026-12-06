//! The questions the core asks, as `NSAlert`s (renderer spec section 9.7,
//! remote-sessions spec 10): what each alert shows and how its answer maps
//! back. Pure code; `mac::dialog` shows them.
//!
//! An alert's buttons are numbered from the right in the order they are
//! added; the first is the default (Return), a button titled "Cancel" is
//! the one Escape presses (AppKit's own rule), and the alert answers 1000
//! for the first button, 1001 for the second, 1002 for the third
//! (`NSAlertFirstButtonReturn` and on). Where the first button is the
//! one titled "Cancel", AppKit gives it Escape and no button Return (a
//! run on a Mac showed it): Return then presses nothing, which is the
//! safe side for the alerts that put Cancel first.

use crabitty_core::{CloseAllPrompt, CloseAnswer, CloseChoice, ClosePrompt, ConfirmRequest};

/// `NSAlertFirstButtonReturn`.
pub(crate) const FIRST_BUTTON: isize = 1000;

/// The title of the button that answers nothing.
pub(crate) const CANCEL: &str = "Cancel";

/// What an alert shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AlertSpec {
    /// The heading (`messageText`).
    pub message: String,
    /// The text under it (`informativeText`).
    pub informative: String,
    /// The buttons, first (default) to last.
    pub buttons: Vec<String>,
    /// The button that does something that cannot be undone
    /// (`hasDestructiveAction`), by index.
    pub destructive: Option<usize>,
    /// The tick box under the text (`suppressionButton`) and its title.
    pub tick: Option<String>,
    /// A text field under the text: its label and its starting text.
    pub field: Option<(String, String)>,
}

/// The answers of the close alert, in the order of its buttons: Detach
/// first (the default) when it is offered, else Cancel first, so that
/// Return never ends anything by itself; Cancel last otherwise.
pub(crate) fn close_buttons(prompt: &ClosePrompt) -> Vec<CloseChoice> {
    let mut out = Vec::new();
    let detach = prompt.no_detach.is_none();
    if detach {
        out.push(CloseChoice::Detach);
    } else {
        out.push(CloseChoice::Cancel);
    }
    out.push(CloseChoice::Close);
    if prompt.close_all.is_some() {
        out.push(CloseChoice::CloseAll);
    }
    if detach {
        out.push(CloseChoice::Cancel);
    }
    out
}

/// The alert for the close question. The list of other sessions and the
/// text on the difference go under the detail (an alert cannot fold text
/// away), the line that says why there is no Detach first.
pub(crate) fn close_alert(prompt: &ClosePrompt, rule_broken: bool) -> AlertSpec {
    let mut informative = String::new();
    if let Some(why) = &prompt.no_detach {
        informative.push_str(why);
        informative.push_str("\n\n");
    }
    informative.push_str(&prompt.detail);
    if let Some(list) = &prompt.others {
        informative.push_str("\n\n");
        informative.push_str(&list.text());
    }
    if !prompt.difference.is_empty() {
        informative.push_str("\n\n");
        informative.push_str(&prompt.difference_label);
        informative.push(' ');
        informative.push_str(&prompt.difference);
    }
    if rule_broken {
        informative.push_str("\n\n");
        informative.push_str(&prompt.name_rule);
    }
    let choices = close_buttons(prompt);
    let buttons = choices
        .iter()
        .map(|c| match c {
            CloseChoice::Detach => prompt.detach.clone(),
            CloseChoice::Close => prompt.close.clone(),
            CloseChoice::CloseAll => prompt.close_all.clone().unwrap_or_default(),
            CloseChoice::Cancel => CANCEL.to_owned(),
        })
        .collect();
    AlertSpec {
        message: prompt.title.clone(),
        informative,
        buttons,
        destructive: choices.iter().position(|c| *c == CloseChoice::Close),
        tick: (!prompt.remember.is_empty()).then(|| prompt.remember.clone()),
        field: prompt
            .name
            .as_ref()
            .filter(|_| prompt.no_detach.is_none())
            .map(|n| (prompt.name_label.clone(), n.clone())),
    }
}

/// What an answer to the close alert means. `Err` with the name typed: the
/// person chose to keep the programs under a name that breaks the rule,
/// and the alert is shown again with the rule (AppKit cannot disable its
/// button while the field changes without a delegate of its own). The tick
/// stores Detach or Close only.
pub(crate) fn close_answer(
    prompt: &ClosePrompt,
    response: isize,
    ticked: bool,
    name: Option<String>,
) -> Result<CloseAnswer, String> {
    let choices = close_buttons(prompt);
    let choice = usize::try_from(response - FIRST_BUTTON)
        .ok()
        .and_then(|i| choices.get(i).copied())
        .unwrap_or(CloseChoice::Cancel);
    let name = prompt
        .name
        .as_ref()
        .filter(|_| prompt.no_detach.is_none())
        .map(|_| name.unwrap_or_default());
    if choice == CloseChoice::Detach
        && let Some(n) = &name
        && !ClosePrompt::name_ok(n)
    {
        return Err(n.clone());
    }
    Ok(CloseAnswer {
        choice,
        remember: ticked && matches!(choice, CloseChoice::Detach | CloseChoice::Close),
        name,
    })
}

/// What the confirmation of Close all says when the button that ends
/// everything was pressed without the tick.
pub(crate) const TICK_FIRST: &str = "Tick the box first to end every session.";

/// The alert for the confirmation of Close all: Cancel first (Escape
/// presses it, and Return presses nothing), the button that ends
/// everything second and destructive, the tick box. `untick`: it was pressed without the tick, and the alert
/// says to tick first.
pub(crate) fn close_all_alert(prompt: &CloseAllPrompt, untick: bool) -> AlertSpec {
    let mut informative = prompt.body();
    if untick {
        informative.push_str("\n\n");
        informative.push_str(TICK_FIRST);
    }
    AlertSpec {
        message: prompt.title.clone(),
        informative,
        buttons: vec![prompt.cancel.clone(), prompt.accept.clone()],
        destructive: Some(1),
        tick: Some(prompt.tick.clone()),
        field: None,
    }
}

/// What an answer to the confirmation of Close all means: `Ok(true)` ends
/// everything (the second button with the tick set and the number known),
/// `Ok(false)` ends nothing, `Err(())` asks again with [`TICK_FIRST`]
/// (the second button without the tick: an alert cannot disable its
/// button while the tick changes).
pub(crate) fn close_all_answer(
    prompt: &CloseAllPrompt,
    response: isize,
    ticked: bool,
) -> Result<bool, ()> {
    if response != FIRST_BUTTON + 1 {
        return Ok(false);
    }
    if prompt.may_accept(ticked) {
        Ok(true)
    } else if ticked {
        // The number is not known: nothing can be confirmed.
        Ok(false)
    } else {
        Err(())
    }
}

/// The alert for a yes or no question.
pub(crate) fn confirm_alert(request: &ConfirmRequest) -> AlertSpec {
    AlertSpec {
        message: request.title.clone(),
        informative: request.detail.clone(),
        buttons: vec![request.accept.clone(), CANCEL.to_owned()],
        destructive: request.destructive.then_some(0),
        tick: None,
        field: None,
    }
}

/// Whether the answer to a yes or no alert was yes.
pub(crate) fn confirmed(response: isize) -> bool {
    response == FIRST_BUTTON
}

/// The question before a program reads the pasteboard (OSC 52).
pub(crate) fn clipboard_read_alert() -> AlertSpec {
    AlertSpec {
        message: "Allow reading the clipboard?".to_owned(),
        informative: format!(
            "A program in this terminal asks to read the clipboard. Allow {} to send what the clipboard holds to it?",
            crabitty_brand::PRODUCT_NAME
        ),
        buttons: vec!["Allow".to_owned(), "Don\u{2019}t Allow".to_owned()],
        destructive: None,
        tick: None,
        field: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(name: Option<&str>) -> ClosePrompt {
        ClosePrompt {
            title: "Close this window?".into(),
            detail: "A program is running.".into(),
            detach: "Keep Running".into(),
            close: "End Programs".into(),
            close_all: None,
            no_detach: None,
            remember: "Do not ask again".into(),
            others: None,
            difference_label: "What is the difference?".into(),
            difference: "Detach keeps it.".into(),
            name: name.map(str::to_owned),
            name_label: "Session name".into(),
            name_rule: "A name is letters, digits and dashes.".into(),
        }
    }

    fn all(count: Option<usize>) -> CloseAllPrompt {
        CloseAllPrompt {
            title: "End all sessions?".into(),
            detail: "Everything ends.".into(),
            ending: crabitty_core::SessionList::Listed(Vec::new()),
            kept: vec!["Other computers are not touched.".into()],
            count,
            tick: "I understand".into(),
            accept: "End all 2 sessions".into(),
            cancel: "Cancel".into(),
        }
    }

    #[test]
    fn the_close_alert_keeps_running_by_default_and_ends_as_the_destructive_choice() {
        // Broken, Return would end the programs, or the buttons would map
        // to the wrong answers.
        let a = close_alert(&prompt(None), false);
        assert_eq!(a.buttons, ["Keep Running", "End Programs", "Cancel"]);
        assert_eq!(a.destructive, Some(1));
        assert!(
            a.informative
                .contains("What is the difference? Detach keeps it.")
        );
        assert_eq!(a.tick.as_deref(), Some("Do not ask again"));
        assert_eq!(a.field, None);
        let a = close_alert(&prompt(Some("work")), true);
        assert_eq!(
            a.field,
            Some(("Session name".to_owned(), "work".to_owned()))
        );
        assert!(
            a.informative
                .ends_with("A name is letters, digits and dashes.")
        );
    }

    #[test]
    fn close_all_is_the_third_answer_and_never_stored() {
        // Broken, the third button would be read as Cancel, or the tick
        // would store Close all.
        let mut p = prompt(None);
        p.close_all = Some("Close all".into());
        p.others = Some(crabitty_core::SessionList::Looking);
        let a = close_alert(&p, false);
        assert_eq!(
            a.buttons,
            ["Keep Running", "End Programs", "Close all", "Cancel"]
        );
        assert!(a.informative.contains("Looking for other sessions"));
        let ans = close_answer(&p, FIRST_BUTTON + 2, true, None).unwrap();
        assert_eq!((ans.choice, ans.remember), (CloseChoice::CloseAll, false));
        assert_eq!(
            close_answer(&p, FIRST_BUTTON + 3, true, None)
                .unwrap()
                .choice,
            CloseChoice::Cancel
        );
    }

    #[test]
    fn without_detach_cancel_is_the_default_and_the_reason_shows() {
        // Broken, Return would end the programs of a window that cannot be
        // detached, or the person would not learn why there is no Detach.
        let mut p = prompt(Some("work"));
        p.no_detach = Some("This window cannot be detached: no daemon.".into());
        p.remember = String::new();
        let a = close_alert(&p, false);
        assert_eq!(a.buttons, ["Cancel", "End Programs"]);
        assert_eq!(a.destructive, Some(1));
        assert_eq!(a.tick, None, "no tick box");
        assert_eq!(a.field, None, "no name field without Detach");
        assert!(
            a.informative
                .starts_with("This window cannot be detached: no daemon.")
        );
        assert_eq!(
            close_answer(&p, FIRST_BUTTON, false, None).unwrap().choice,
            CloseChoice::Cancel
        );
        assert_eq!(
            close_answer(&p, FIRST_BUTTON + 1, false, None)
                .unwrap()
                .choice,
            CloseChoice::Close
        );
    }

    #[test]
    fn close_all_needs_its_tick_and_cancel_is_first() {
        // Broken, one press of Return or of the button would end every
        // session without the tick.
        let p = all(Some(2));
        let a = close_all_alert(&p, false);
        assert_eq!(a.buttons, ["Cancel", "End all 2 sessions"]);
        assert_eq!(a.destructive, Some(1));
        assert_eq!(a.tick.as_deref(), Some("I understand"));
        assert_eq!(close_all_answer(&p, FIRST_BUTTON, true), Ok(false));
        assert_eq!(close_all_answer(&p, FIRST_BUTTON + 1, false), Err(()));
        assert_eq!(close_all_answer(&p, FIRST_BUTTON + 1, true), Ok(true));
        assert!(close_all_alert(&p, true).informative.ends_with(TICK_FIRST));
        // A number that is not known confirms nothing.
        assert_eq!(
            close_all_answer(&all(None), FIRST_BUTTON + 1, true),
            Ok(false)
        );
    }

    #[test]
    fn close_answers_map_by_button() {
        let p = prompt(None);
        let a = close_answer(&p, FIRST_BUTTON, true, None).unwrap();
        assert_eq!(
            (a.choice, a.remember, a.name),
            (CloseChoice::Detach, true, None)
        );
        let a = close_answer(&p, FIRST_BUTTON + 1, false, None).unwrap();
        assert_eq!(a.choice, CloseChoice::Close);
        // Cancel (also Escape, also a closed alert) never stores anything.
        let a = close_answer(&p, FIRST_BUTTON + 2, true, None).unwrap();
        assert_eq!((a.choice, a.remember), (CloseChoice::Cancel, false));
        let a = close_answer(&p, 0, true, None).unwrap();
        assert_eq!(a.choice, CloseChoice::Cancel);
    }

    #[test]
    fn a_name_that_breaks_the_rule_asks_again() {
        let p = prompt(Some("work"));
        let a = close_answer(&p, FIRST_BUTTON, false, Some("work-2".into())).unwrap();
        assert_eq!(a.name.as_deref(), Some("work-2"));
        let bad = "no spaces allowed here";
        if !ClosePrompt::name_ok(bad) {
            assert_eq!(
                close_answer(&p, FIRST_BUTTON, false, Some(bad.into())),
                Err(bad.to_owned())
            );
        }
        // Ending the programs does not need a good name.
        assert!(close_answer(&p, FIRST_BUTTON + 1, false, Some(bad.into())).is_ok());
    }

    #[test]
    fn confirmations() {
        let r = ConfirmRequest {
            title: "Paste?".into(),
            detail: "Many lines.".into(),
            accept: "Paste".into(),
            destructive: true,
        };
        let a = confirm_alert(&r);
        assert_eq!(a.buttons, ["Paste", "Cancel"]);
        assert_eq!(a.destructive, Some(0));
        assert!(confirmed(FIRST_BUTTON));
        assert!(!confirmed(FIRST_BUTTON + 1));
        let a = clipboard_read_alert();
        assert_eq!(a.buttons.len(), 2);
        assert!(!a.informative.contains("OSC"));
    }
}
