//! The questions the core asks, as `NSAlert`s (renderer spec section 9.7,
//! remote-sessions spec 10): what each alert shows and how its answer maps
//! back. Pure code; `mac::dialog` shows them.
//!
//! An alert's buttons are numbered from the right in the order they are
//! added; the first is the default (Return), a button titled "Cancel" is
//! the one Escape presses (AppKit's own rule), and the alert answers 1000
//! for the first button, 1001 for the second, 1002 for the third
//! (`NSAlertFirstButtonReturn` and on).

use crabitty_core::{CloseAnswer, CloseChoice, ClosePrompt, ConfirmRequest};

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

/// The alert for the close question.
pub(crate) fn close_alert(prompt: &ClosePrompt, rule_broken: bool) -> AlertSpec {
    let mut informative = prompt.detail.clone();
    if rule_broken {
        informative.push_str("\n\n");
        informative.push_str(&prompt.name_rule);
    }
    AlertSpec {
        message: prompt.title.clone(),
        informative,
        buttons: vec![
            prompt.detach.clone(),
            prompt.close.clone(),
            CANCEL.to_owned(),
        ],
        destructive: Some(1),
        tick: Some(prompt.remember.clone()),
        field: prompt
            .name
            .as_ref()
            .map(|n| (prompt.name_label.clone(), n.clone())),
    }
}

/// What an answer to the close alert means. `Err` with the name typed: the
/// person chose to keep the programs under a name that breaks the rule,
/// and the alert is shown again with the rule (AppKit cannot disable its
/// button while the field changes without a delegate of its own).
pub(crate) fn close_answer(
    prompt: &ClosePrompt,
    response: isize,
    ticked: bool,
    name: Option<String>,
) -> Result<CloseAnswer, String> {
    let choice = match response - FIRST_BUTTON {
        0 => CloseChoice::Detach,
        1 => CloseChoice::Close,
        _ => CloseChoice::Cancel,
    };
    let name = prompt.name.as_ref().map(|_| name.unwrap_or_default());
    if choice == CloseChoice::Detach
        && let Some(n) = &name
        && !ClosePrompt::name_ok(n)
    {
        return Err(n.clone());
    }
    Ok(CloseAnswer {
        choice,
        remember: ticked && choice != CloseChoice::Cancel,
        name,
    })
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
            remember: "Do not ask again".into(),
            name: name.map(str::to_owned),
            name_label: "Session name".into(),
            name_rule: "A name is letters, digits and dashes.".into(),
        }
    }

    #[test]
    fn the_close_alert_keeps_running_by_default_and_ends_as_the_destructive_choice() {
        let a = close_alert(&prompt(None), false);
        assert_eq!(a.buttons, ["Keep Running", "End Programs", "Cancel"]);
        assert_eq!(a.destructive, Some(1));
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
