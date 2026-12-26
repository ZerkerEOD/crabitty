//! The arguments after the word that selects the screen.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use super::app::Page;
use super::request::Back;

/// The word with which the guardian starts the screen itself; its value is
/// the file for a request.
pub const INNER: &str = "inner";

/// The word with which the guardian starts this program for a moment to take
/// the terminal back from a program that was killed.
pub const FOREGROUND: &str = "foreground";

/// What was asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Args {
    /// `--at FOLDER`.
    pub at: Option<PathBuf>,
    /// `--page activity`.
    pub page: Page,
    /// From the guardian: where a request is written.
    pub request: Option<PathBuf>,
    /// From the guardian: coming back from a program.
    pub back: Option<Back>,
}

/// Whether these are the guardian's own arguments.
#[must_use]
pub fn is_inner(args: &[OsString]) -> bool {
    args.first().is_some_and(|a| a == INNER)
}

/// Reads the arguments.
///
/// # Errors
/// What is wrong with them.
pub fn parse(args: &[OsString]) -> Result<Args, String> {
    let mut out = Args::default();
    let mut rest = args.iter();
    let inner = is_inner(args);
    if inner {
        rest.next();
        out.request = Some(rest.next().ok_or("a file must follow")?.into());
    }
    while let Some(a) = rest.next() {
        let mut value = |what: &str| -> Result<&OsStr, String> {
            rest.next()
                .map(OsString::as_os_str)
                .ok_or_else(|| format!("{what} must follow {}", a.to_string_lossy()))
        };
        match a.to_str() {
            Some("--at") => {
                let p = value("a folder")?;
                if p.is_empty() {
                    return Err("the folder after --at is empty".to_owned());
                }
                out.at = Some(clean(PathBuf::from(p)));
            }
            Some("--page") => {
                out.page = match value("a page")?.to_str() {
                    Some("activity") => Page::Activity,
                    Some("repositories") => Page::Repositories,
                    _ => return Err("the pages are repositories and activity".to_owned()),
                };
            }
            Some("--back") if inner => {
                let v = value("a place")?;
                // A place that is not understood is no reason not to start.
                out.back = v.to_str().and_then(|v| serde_json::from_str(v).ok());
            }
            _ => {
                return Err(format!("{} is not understood", a.to_string_lossy()));
            }
        }
    }
    Ok(out)
}

/// The whole path, from the current folder, without `.` and a slash at the
/// end.
fn clean(p: PathBuf) -> PathBuf {
    std::path::absolute(&p).unwrap_or(p).components().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(w: &[&str]) -> Vec<OsString> {
        w.iter().map(OsString::from).collect()
    }

    /// Broken, this shows the plugin's own way in (`--at`, `--page`) not
    /// understood, or a person able to give the guardian's word by accident.
    #[test]
    fn the_documented_arguments() {
        let here = std::env::current_dir().unwrap();
        let a = parse(&words(&["--at", ".", "--page", "activity"])).unwrap();
        assert_eq!(a.at.as_deref(), Some(here.as_path()));
        assert_eq!(a.page, Page::Activity);
        assert_eq!(a.request, None);
        for bad in [
            &["--at"][..],
            &["--at", ""],
            &["--page", "x"],
            &["--back", "{}"],
            &["folder"],
            &[INNER],
        ] {
            assert!(parse(&words(bad)).is_err(), "{bad:?}");
        }
        let a = parse(&words(&[
            INNER,
            "/x/y.json",
            "--back",
            "{\"changes\":true}",
        ]))
        .unwrap();
        assert_eq!(a.request, Some("/x/y.json".into()));
        assert!(a.back.unwrap().changes);
        let a = parse(&words(&[INNER, "/x/y.json", "--back", "rubbish"])).unwrap();
        assert_eq!(a.back, None);
    }
}
