//! What a window shows, written into a file for a test that drives the
//! real program from outside (`tests/history_e2e.rs`), only while the
//! test variable [`variable`] names that file. The window draws its own
//! content, so nothing outside the process can read it otherwise; the
//! macOS shell's testing module reads the same facts in process
//! (`TerminalWindow::view_facts`).
//!
//! What it exposes, and nothing else: while a view tab is shown, the
//! tab's plugin and view, breadcrumb, query, hits (source, block, title)
//! with the selected one, the timeline's title and selected block, and
//! the display pane's rows; while none is, the rows of the focused pane.
//! Each is what the window shows at that moment. Without the variable no
//! file is written and nothing is read (one check of a value read once
//! per process). A release build never writes it at all: the variable is
//! honoured only where debug assertions are on (the builds the tests
//! run), so that no installed program can be made to write its screen
//! into a file through its environment.
//!
//! The file is rewritten after a frame whose facts changed, in place (a
//! reader holding it open never stops a write); its last line is `end`,
//! so a reader that met a half-written file tries again.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use crabitty_core::views::ViewFacts;

/// The test variable: the file to write.
pub(crate) fn variable() -> String {
    format!("{}_TEST_VIEW_REPORT", crabitty_brand::ENV_PREFIX)
}

/// The file the variable names, read once per process. Only in a build
/// with debug assertions, which is what the tests build and run: a
/// released program writes what it shows nowhere, whatever its
/// environment says.
fn target() -> Option<&'static PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    static TARGET: OnceLock<Option<PathBuf>> = OnceLock::new();
    TARGET
        .get_or_init(|| {
            std::env::var_os(variable())
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .as_ref()
}

/// One line's value: no line breaks.
fn one_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

/// The report's text for `facts` (a view tab shown) or, without one, the
/// focused pane's `pane_rows`.
pub(crate) fn text(facts: Option<&ViewFacts>, pane_rows: &[String]) -> String {
    let mut out = String::new();
    let mut line = |k: &str, v: &str| {
        out.push_str(k);
        if !v.is_empty() {
            out.push(' ');
            out.push_str(&one_line(v));
        }
        out.push('\n');
    };
    match facts {
        None => {
            line("shown", "false");
            for r in pane_rows {
                line("pane", r);
            }
        }
        Some(f) => {
            line("shown", "true");
            line("view", &format!("{}/{}", f.plugin, f.view));
            line("crumb", &f.breadcrumb);
            if let Some(q) = &f.query {
                // `query` alone is the empty query.
                line("query", q);
            }
            for (i, (source, block, title)) in f.hits.iter().enumerate() {
                line(
                    "hit",
                    &format!(
                        "{i}\t{}\t{}\t{}",
                        one_line(source).replace('\t', " "),
                        block.as_deref().unwrap_or("-").replace('\t', " "),
                        title.replace('\t', " ")
                    ),
                );
            }
            if let Some(i) = f.selected_hit {
                line("selected", &i.to_string());
            }
            if let Some(p) = &f.page_title {
                line("page", p);
            }
            if let Some(b) = &f.selected_block {
                line("block", b);
            }
            for r in &f.rows {
                line("row", r);
            }
        }
    }
    line("end", "");
    out
}

/// After a frame of `t`: the report, when the test variable is set and
/// what it says changed. A failed write is tried again after the next
/// frame.
pub(crate) fn after_frame(t: &crabitty_core::TerminalWindow) {
    static LAST: Mutex<String> = Mutex::new(String::new());
    let Some(path) = target() else {
        return;
    };
    let facts = t.view_facts();
    let rows: Vec<String> = if facts.is_some() {
        Vec::new()
    } else {
        let p = t.pane().lock();
        (0..p.size().rows)
            .filter_map(|r| p.grid().active_row(r))
            .map(|r| r.text().trim_end().to_owned())
            .collect()
    };
    let report = text(facts.as_ref(), &rows);
    let Ok(mut last) = LAST.lock() else {
        return;
    };
    if *last == report {
        return;
    }
    if std::fs::write(path, &report).is_ok() {
        *last = report;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_says_the_selected_hit_the_page_and_the_rows_and_ends_with_end() {
        // Broken, the test that drives the program from outside would read
        // another hit as selected, miss the query or the page, take a
        // half-written file as whole, or see a line break inside a value.
        let f = ViewFacts {
            plugin: "p".into(),
            view: "history".into(),
            breadcrumb: "Search".into(),
            query: Some("make".into()),
            hits: vec![
                (
                    "scope".into(),
                    Some("local".into()),
                    "Searching this computer.".into(),
                ),
                ("w|1".into(), None, "make\ttest".into()),
            ],
            selected_hit: Some(1),
            page_title: None,
            selected_block: None,
            rows: vec!["a\nb".into()],
        };
        let t = text(Some(&f), &[]);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(
            lines,
            [
                "shown true",
                "view p/history",
                "crumb Search",
                "query make",
                "hit 0\tscope\tlocal\tSearching this computer.",
                "hit 1\tw|1\t-\tmake test",
                "selected 1",
                "row a b",
                "end",
            ]
        );
        let none = text(None, &["PS C:\\>".into()]);
        assert_eq!(none, "shown false\npane PS C:\\>\nend\n");
        let empty = ViewFacts {
            query: Some(String::new()),
            page_title: Some("What".into()),
            selected_block: Some("local".into()),
            ..ViewFacts::default()
        };
        let t = text(Some(&empty), &[]);
        assert!(t.contains("\nquery\n"), "{t}");
        assert!(t.contains("\npage What\nblock local\n"), "{t}");
    }

    #[test]
    fn the_variable_carries_the_product_prefix() {
        assert!(variable().starts_with(crabitty_brand::ENV_PREFIX));
        assert!(variable().ends_with("_TEST_VIEW_REPORT"));
    }
}
