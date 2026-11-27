//! The kept text of plain windows (`restore.persist_scrollback`): the
//! shell's part. The store, its files and its thread are the core's
//! (`crabitty_core::kept_text`); this module tells it the setting, the
//! records a restore uses and the moments the records go.
//!
//! Only a process that records its windows takes part (the restore
//! module calls in here only then), so a test or one-off process never
//! touches the files.

use std::path::PathBuf;
use std::rc::Rc;

use crabitty_config::Config;
use crabitty_core::window_registry::Document;
use crabitty_core::window_registry::store::Orphan;

use super::app::App;

/// The user's state folder.
fn state_dir() -> Option<PathBuf> {
    crabitty_config::dirs::AppDirs::from_env().map(|d| d.state)
}

/// The first frame is on screen: the setting is applied for the first
/// time, which removes the files the setting does not keep (all of them
/// when it is off, those no record names when it is on), on the store's
/// thread.
pub(crate) fn started(app: &Rc<App>) {
    let (Some(dir), Some(config)) = (state_dir(), app.config_in_force()) else {
        return;
    };
    let instance = app.instance.borrow();
    instance
        .process_state()
        .kept_text()
        .set_on(config.restore.persist_scrollback, &dir);
}

/// A reload brought `config`: turned off, every file goes; turned on,
/// every open window reports its panes.
pub(crate) fn config_reloaded(app: &Rc<App>, config: &Config) {
    let Some(dir) = state_dir() else { return };
    let on = config.restore.persist_scrollback;
    let was = {
        let instance = app.instance.borrow();
        let kept = instance.process_state().kept_text();
        let was = kept.is_on();
        kept.set_on(on, &dir);
        was
    };
    if on && !was {
        for s in app.shells() {
            s.with_term(|t, _| t.report_kept_text());
        }
    }
}

/// A restore of `orphans` begins: their windows' panes may show their
/// kept text.
pub(crate) fn restoring(app: &App, orphans: &[Orphan]) {
    let (Some(dir), Some(config)) = (state_dir(), app.config_in_force()) else {
        return;
    };
    let docs: Vec<&Document> = orphans.iter().map(Orphan::document).collect();
    app.instance.borrow().process_state().kept_text().restoring(
        config.restore.persist_scrollback,
        &dir,
        &docs,
    );
}

/// This process stopped recording its windows: its own files go.
pub(crate) fn recording_stopped(app: &App) {
    app.instance
        .borrow()
        .process_state()
        .kept_text()
        .recording_stopped();
}

/// Records were consumed by a restore or forgotten: the files no record
/// names go.
pub(crate) fn records_gone(app: &App) {
    app.instance.borrow().process_state().kept_text().sweep();
}
