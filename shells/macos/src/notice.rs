//! Errors a person must see. The app started from the Finder has a
//! standard error nobody reads, so what the GTK shell prints and also shows
//! (or what only a terminal would show) reaches a window here: as the
//! window's warning notice while a terminal window is open, as an alert
//! when none is (start-up). Pure code: the sentences; `mac::notice` shows
//! them.

use crate::dialog::AlertSpec;

/// `what` and `why` as one sentence a person reads: "Cannot open a window:
/// the font was not found." (capital first letter, one full stop).
pub(crate) fn sentence(what: &str, why: &str) -> String {
    let what = what.trim().trim_end_matches(['.', ':']);
    let why = why.trim().trim_end_matches('.');
    let mut s = if why.is_empty() {
        what.to_owned()
    } else {
        format!("{what}: {why}")
    };
    if let Some(first) = s.chars().next() {
        let up: String = first.to_uppercase().collect();
        s.replace_range(..first.len_utf8(), &up);
    }
    s.push('.');
    s
}

/// The alert of a start that failed before any window opened.
pub(crate) fn startup_alert(what: &str, why: &str) -> AlertSpec {
    AlertSpec {
        message: format!("{} cannot start", crabitty_brand::PRODUCT_NAME),
        informative: sentence(what, why),
        buttons: vec!["Quit".to_owned()],
        destructive: None,
        tick: None,
        field: None,
    }
}

/// The alert of an error when no terminal window is open to show it.
pub(crate) fn error_alert(text: &str) -> AlertSpec {
    AlertSpec {
        message: text.to_owned(),
        informative: String::new(),
        buttons: vec!["OK".to_owned()],
        destructive: None,
        tick: None,
        field: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_read_as_one_sentence() {
        assert_eq!(
            sentence("cannot open a window", "no such profile \"work\""),
            "Cannot open a window: no such profile \"work\"."
        );
        assert_eq!(sentence("no usable GPU:", "  "), "No usable GPU.");
        assert_eq!(sentence("é", "x."), "É: x.");
        let a = startup_alert("no usable GPU", "the device was lost");
        assert!(a.message.ends_with("cannot start"));
        assert_eq!(a.informative, "No usable GPU: the device was lost.");
        assert_eq!(a.buttons, ["Quit"]);
        assert_eq!(error_alert("Not saved.").buttons, ["OK"]);
    }
}
