//! The loop on the terminal: probe, the alternate screen, input, snapshots
//! and answers in, frames and effects out, and the restore on every way out.
//!
//! **Nothing is read that is not for the screen.** The terminal's input is
//! read one key at a time ([`super::typed`]), and only while the loop
//! waits: the reader thread gets a leave for each key. A key that opens
//! something here or leaves is therefore the last thing taken from the
//! terminal. What was typed behind it is still there for the shell, editor
//! or agent that has the terminal next, and no read of ours waits beside
//! theirs. A read that waits cannot be called back, so where one does (a
//! lone Escape is known only by nothing following it) the terminal is given
//! back last, right before this process ends.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crabitty_core::shown_time::ShownZone;
use crabitty_tui::app::run::{FRAME_INTERVAL, Io};
use crabitty_tui::app::term::Restorer;
use crabitty_tui::canvas::Canvas;
use crabitty_tui::probe::ProbeContext;
use crabitty_tui::{InputDecoder, OuterCaps, OuterInput, Probe, ProbeState, encode};

use super::app::{App, Effect, Start};
use super::open::{Openers, Plan};
use super::outside::{Outside, run_or_look_again};
use super::request::Request;
use super::source::Source;
use super::typed::{Follow, Piece, read_one};
use super::view_state::ViewState;
use crate::product::Product;
use crate::settings::Settings;
use crate::store::Wake;

/// Least time between two writes of the view state.
pub const SAVE_INTERVAL: Duration = Duration::from_secs(1);
/// How often ages are looked at again (nothing is written when no age on
/// the screen changed).
const AGES: Duration = Duration::from_secs(30);

/// Starts the reading side with the settings and what it calls when it has
/// something new.
pub type MakeSource = Box<dyn FnOnce(Settings, Wake) -> Box<dyn Source>>;
/// Watches the settings: calls what it is given when they changed, until
/// the value it returns is dropped.
pub type Watch = Box<dyn FnOnce(Box<dyn Fn() + Send + Sync>) -> Option<Box<dyn Send>>>;

/// Everything the loop works with.
pub struct Parts {
    /// The reading side.
    pub source: MakeSource,
    /// What happens outside the screen.
    pub outside: Arc<dyn Outside>,
    /// The watch over the settings.
    pub watch: Watch,
    /// How things open.
    pub openers: Openers,
    /// The settings to start with.
    pub settings: Settings,
    /// What to say about them.
    pub notes: Vec<String>,
    /// The file of the view state; `None`: nothing is remembered.
    pub state_file: Option<PathBuf>,
    /// Where to start.
    pub start: Start,
    /// The zone times are shown in.
    pub zone: ShownZone,
    /// Milliseconds since 1970.
    pub clock: Box<dyn Fn() -> u64>,
    /// What the environment says about the terminal.
    pub terminal: ProbeContext,
}

/// How the screen ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The person left.
    Left,
    /// This is to run here, then the screen comes back.
    Here(Request),
    /// Why it could not go on.
    Failed(String),
}

enum Ev {
    Input(Piece),
    InputClosed,
    Resized,
    Wake,
    Settings,
    /// Something was opened or not, and the product's programs when they had
    /// to be looked for again.
    Opened(Result<String, String>, Option<Product>),
    /// Whether git knows the person's address.
    Address(bool),
}

/// Puts the terminal back when the loop ends, before the reading side is
/// told to stop: that may wait a moment for its threads, and nobody should
/// have to watch it.
///
/// Not while a read of the input waits: until this process is gone it would
/// take the first keys typed for whoever has the terminal by then.
struct RestoreFirst<'a> {
    restorer: &'a Restorer,
    reading: &'a Cell<bool>,
}

impl Drop for RestoreFirst<'_> {
    fn drop(&mut self) {
        if !self.reading.get() {
            self.restorer.restore(&[]);
        }
    }
}

/// Runs the screen until it ends; the terminal is restored when this
/// returns.
#[must_use]
pub fn run_on(io: Io, parts: Parts) -> Outcome {
    let (tx, rx) = mpsc::channel();
    let Io {
        restorer,
        size,
        on_resize,
        mut input,
    } = io;
    {
        let tx = tx.clone();
        on_resize(Box::new(move || {
            let _ = tx.send(Ev::Resized);
        }));
    }
    let (leave, leaves) = mpsc::channel::<()>();
    {
        let tx = tx.clone();
        let started = std::thread::Builder::new()
            .name("screen-input".into())
            .spawn(move || {
                let mut follow = Follow::default();
                while leaves.recv().is_ok() {
                    let to = |p| tx.send(Ev::Input(p)).is_ok();
                    if !read_one(&mut *input, &mut follow, to) {
                        let _ = tx.send(Ev::InputClosed);
                        return;
                    }
                }
            });
        if started.is_err() {
            restorer.restore(&[]);
            return Outcome::Failed("the input of the terminal could not be read".to_owned());
        }
    }
    let outcome = Loop {
        rx,
        tx,
        woken: Arc::new(AtomicBool::new(false)),
        restorer: restorer.clone(),
        leave,
        reading: Cell::new(false),
    }
    .main(size.as_ref(), parts);
    restorer.restore(&[]);
    outcome
}

struct Loop {
    rx: Receiver<Ev>,
    tx: Sender<Ev>,
    /// A wake is in the queue already.
    woken: Arc<AtomicBool>,
    restorer: Restorer,
    /// Lets the reader read one key.
    leave: Sender<()>,
    /// It was let and has not read it to its end.
    reading: Cell<bool>,
}

/// The view state's file, written when it changed, at most once a second.
struct Saver {
    file: Option<PathBuf>,
    waiting: Option<ViewState>,
    last: Option<Instant>,
}

impl Saver {
    fn deadline(&self) -> Option<Instant> {
        self.waiting
            .as_ref()
            .map(|_| self.last.map_or_else(Instant::now, |l| l + SAVE_INTERVAL))
    }

    fn save(&mut self, now: Instant, at_once: bool) {
        if !at_once && self.last.is_some_and(|l| now < l + SAVE_INTERVAL) {
            return;
        }
        if let (Some(v), Some(f)) = (self.waiting.take(), &self.file) {
            // Not said when it fails: the screen works without it, and it
            // would be said every second.
            let _ = v.save(f);
            self.last = Some(now);
        }
    }
}

impl Loop {
    /// Waits for what comes next, the terminal's input included.
    fn next(&self, deadline: Option<Instant>) -> Option<Ev> {
        if !self.reading.replace(true) {
            // Fails only when the reader ended, which it said.
            let _ = self.leave.send(());
        }
        let ev = match deadline {
            None => self.rx.recv().ok(),
            Some(d) => match self
                .rx
                .recv_timeout(d.saturating_duration_since(Instant::now()))
            {
                Ok(e) => Some(e),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => Some(Ev::InputClosed),
            },
        };
        match ev {
            Some(Ev::Wake) => self.woken.store(false, Ordering::Release),
            Some(Ev::Input(ref p)) => self.reading.set(p.more),
            Some(Ev::InputClosed) => self.reading.set(false),
            _ => {}
        }
        ev
    }

    fn wake(&self) -> Wake {
        let tx = Mutex::new(self.tx.clone());
        let woken = self.woken.clone();
        Box::new(move || {
            if !woken.swap(true, Ordering::AcqRel) {
                let _ = tx
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .send(Ev::Wake);
            }
        })
    }

    /// Asks the terminal what it can do; `None` when it closed.
    fn probe(&self, ctx: ProbeContext, resettled: &mut bool) -> Option<(OuterCaps, Vec<u8>)> {
        let mut probe = Probe::with_context(Instant::now(), ctx);
        self.restorer.write(&probe.request_bytes());
        loop {
            let state = match self.next(Some(probe.deadline())) {
                Some(Ev::Input(p)) => probe.feed(&p.bytes, Instant::now()),
                Some(Ev::InputClosed) => return None,
                Some(Ev::Settings) => {
                    *resettled = true;
                    probe.poll(Instant::now())
                }
                // The size and the snapshot are read when the screen is
                // entered.
                _ => probe.poll(Instant::now()),
            };
            if let ProbeState::Done(c) = state {
                return Some((c, probe.take_unconsumed()));
            }
        }
    }

    fn main(&self, size_of: &dyn Fn() -> Option<(u16, u16)>, parts: Parts) -> Outcome {
        const CLOSED: &str = "the terminal closed";
        let Parts {
            source,
            outside,
            watch,
            mut openers,
            settings,
            notes,
            state_file,
            start,
            zone,
            clock,
            terminal,
        } = parts;
        // Reading starts before the terminal is asked: the first frame has
        // more to show.
        let source = source(settings.clone(), self.wake());
        let _restore_first = RestoreFirst {
            restorer: &self.restorer,
            reading: &self.reading,
        };
        let _watching = watch({
            let tx = Mutex::new(self.tx.clone());
            Box::new(move || {
                let _ = tx
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .send(Ev::Settings);
            })
        });
        let mut resettled = false;
        let Some((caps, typed)) = self.probe(terminal, &mut resettled) else {
            return Outcome::Failed(CLOSED.to_owned());
        };
        let view = state_file
            .as_deref()
            .map(ViewState::load)
            .unwrap_or_default();
        let size = size_of().unwrap_or((80, 24));
        let now = Instant::now();
        let mut app = App::new(
            settings,
            openers.places(),
            source.snapshot(),
            view,
            start,
            size,
            zone,
            clock(),
            now,
        );
        if let Some(n) = notes.first()
            && !app.has_message()
        {
            app.say(n.clone(), true, now);
        }
        source.set_focused(true);
        self.restorer.enter(&caps);
        let mut out = Vec::new();
        encode::title("Repositories", &mut out);
        self.restorer.write(&out);
        let mut canvas = Canvas::new(size.0, size.1);
        let mut decoder = InputDecoder::default();
        let mut saver = Saver {
            file: state_file,
            waiting: None,
            last: None,
        };
        let mut waiting: Vec<OuterInput> = decoder.feed(&typed, now);
        if resettled {
            let _ = self.tx.send(Ev::Settings);
        }
        let mut dirty = true;
        let mut last_frame: Option<Instant> = None;
        let mut ages = now + AGES;
        loop {
            let now = Instant::now();
            for e in waiting.drain(..) {
                app.input(e, now);
                // Each one at once: the next key may be meant for what this
                // one opened.
                if let Some(end) =
                    self.effects(&mut app, source.as_ref(), &outside, &openers, &caps)
                {
                    if let Some(v) = app.take_changed_view() {
                        saver.waiting = Some(v);
                    }
                    saver.save(now, true);
                    return end;
                }
            }
            app.tick(clock(), now);
            if let Some(end) = self.effects(&mut app, source.as_ref(), &outside, &openers, &caps) {
                saver.save(now, true);
                return end;
            }
            if let Some(v) = app.take_changed_view() {
                saver.waiting = Some(v);
            }
            saver.save(now, false);
            // Not in the middle of a key: drawing takes longer than its bytes.
            let in_key = decoder.deadline().is_some();
            if dirty && !in_key && last_frame.is_none_or(|l| now >= l + FRAME_INTERVAL) {
                app.draw(&mut canvas);
                let mut out = Vec::new();
                canvas.flush(&caps, &mut out);
                self.restorer.write(&out);
                last_frame = Some(now);
                dirty = false;
            }
            let frame = last_frame
                .filter(|_| dirty && !in_key)
                .map(|l| l + FRAME_INTERVAL);
            let deadline = [
                Some(ages),
                frame,
                decoder.deadline(),
                app.deadline(),
                saver.deadline(),
            ]
            .into_iter()
            .flatten()
            .min();
            let ev = self.next(deadline);
            let now = Instant::now();
            match ev {
                Some(Ev::Input(p)) => {
                    waiting = decoder.feed(&p.bytes, p.at);
                    dirty = true;
                }
                Some(Ev::InputClosed) => {
                    if let Some(v) = app.take_changed_view() {
                        saver.waiting = Some(v);
                    }
                    saver.save(now, true);
                    return Outcome::Failed(CLOSED.to_owned());
                }
                Some(Ev::Resized) => {
                    if let Some((c, r)) = size_of() {
                        app.resize(c, r);
                        // Drawn whole even at the same size: it may have been
                        // another one in between, and the terminal moved
                        // what it showed.
                        canvas.invalidate();
                        dirty = true;
                    }
                }
                Some(Ev::Wake) => {
                    app.set_snapshot(source.snapshot(), now);
                    app.set_details(source.details());
                    app.set_activity(source.activity());
                    dirty = true;
                }
                Some(Ev::Settings) => {
                    let (s, notes) = outside.settings();
                    if s != *app.settings() {
                        source.set_settings(s.clone());
                        app.set_settings(s);
                    }
                    if let Some(n) = notes.first() {
                        app.say(n.clone(), true, now);
                    }
                    dirty = true;
                }
                Some(Ev::Opened(r, product)) => {
                    if let Some(p) = product {
                        openers.product = p;
                        app.set_places(openers.places());
                    }
                    match r {
                        Ok(done) => app.say(done, false, now),
                        Err(why) => app.say(why, true, now),
                    }
                    dirty = true;
                }
                Some(Ev::Address(known)) => {
                    app.set_address_known(known);
                    dirty = true;
                }
                None => {
                    waiting = decoder.timeout(now);
                    // A message ended, a key was decided, an age went on.
                    dirty = true;
                }
            }
            if ages <= now {
                ages = now + AGES;
                dirty = true;
            }
        }
    }

    /// Carries out what the state asked for; `Some` when the screen ends.
    fn effects(
        &self,
        app: &mut App,
        source: &dyn Source,
        outside: &Arc<dyn Outside>,
        openers: &Openers,
        caps: &OuterCaps,
    ) -> Option<Outcome> {
        for e in app.take_effects() {
            let now = Instant::now();
            match e {
                Effect::Leave => return Some(Outcome::Left),
                Effect::Visible(folders) => source.set_visible(&folders),
                Effect::Focus(on) => source.set_focused(on),
                Effect::ReadAgain => source.read_all_again(),
                Effect::ReadNotPlain(folder, always) => source.read_not_plain(&folder, always),
                Effect::Details(folder) => {
                    source.want_details(&folder);
                    app.set_details(source.details());
                }
                Effect::Activity(scope, everybody) => {
                    source.want_activity(scope.as_deref(), everybody);
                    app.set_activity(source.activity());
                }
                Effect::Address(repositories) => {
                    let (tx, outside) = (self.tx.clone(), outside.clone());
                    // Without the thread the line is not shown.
                    let _ = std::thread::Builder::new()
                        .name("address".into())
                        .spawn(move || {
                            let known = outside.knows_address(&repositories);
                            let _ = tx.send(Ev::Address(known));
                        });
                }
                Effect::Open {
                    what,
                    place,
                    dir,
                    name,
                } => match openers.plan(app.settings(), &what, place, &dir, &name, &app.back()) {
                    Ok(Plan::Here(r)) => return Some(Outcome::Here(r)),
                    Ok(Plan::Run(command)) => {
                        let (tx, outside) = (self.tx.clone(), outside.clone());
                        let started =
                            std::thread::Builder::new()
                                .name("open".into())
                                .spawn(move || {
                                    let (r, product) = run_or_look_again(&*outside, &command);
                                    let r = r.map(|()| command.done.clone());
                                    let _ = tx.send(Ev::Opened(r, product));
                                });
                        if started.is_err() {
                            app.say("The system has no room for another thread.", true, now);
                        }
                    }
                    Err(why) => app.say(why, true, now),
                },
                Effect::Add(folder) => {
                    if !folder.is_dir() {
                        app.location_refused(&folder, "There is no such folder.".to_owned());
                        continue;
                    }
                    match outside.add_folder(&folder) {
                        Ok(()) => {
                            app.say("Added. It is being read.", false, now);
                            let _ = self.tx.send(Ev::Settings);
                        }
                        Err(e) => {
                            let mut wanted = app.settings().folders.clone();
                            wanted.push(folder);
                            app.edit_failed(&e, &wanted);
                        }
                    }
                }
                Effect::Remove(folder) => match outside.remove_folder(&folder) {
                    Ok(()) => {
                        app.say("Removed from your locations.", false, now);
                        let _ = self.tx.send(Ev::Settings);
                    }
                    Err(e) => {
                        let mut wanted = app.settings().folders.clone();
                        wanted.retain(|f| *f != folder);
                        app.edit_failed(&e, &wanted);
                    }
                },
                Effect::Copy(path) => {
                    let mut out = Vec::new();
                    let text = path.to_string_lossy();
                    let copied = path.to_str().is_some()
                        && encode::clipboard_write(caps, text.as_bytes(), &mut out);
                    self.restorer.write(&out);
                    if copied {
                        app.say("Copied the path.", false, now);
                    } else {
                        app.say("The path could not be copied.", true, now);
                    }
                }
            }
        }
        None
    }
}
