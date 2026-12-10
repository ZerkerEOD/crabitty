//! The reader thread (plugins spec 29.3): questions to this instance's own
//! log are answered here, off the service's main loop, so a long search
//! never delays the intake of events. The thread reads the log with
//! read-only handles (complete lines only) and keeps the index; the writer
//! stays on the main loop. [`Reader::spawn_read_only`] is the same thread
//! for a process that reads another's log: it writes nothing.
//!
//! At most [`MAX_QUEUE`] asks wait; one more drops the oldest waiting
//! search (answered [`QueryError::Cancelled`]), or is refused
//! [`QueryError::Busy`] when none waits. Answers are taken without blocking.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::query::{
    At, Details, Engine, Filter, Hits, OutPage, OutputSource, PaneSummary, QueryError, Timeline,
    VerifySummary,
};

/// Asks that may wait.
pub const MAX_QUEUE: usize = 8;

/// Who asked: a number the asker chose.
pub type Ticket = u64;

/// A question.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    /// [`Engine::search`].
    Search {
        /// The filter.
        filter: Filter,
        /// Where to go on.
        cursor: Option<String>,
        /// Most rows.
        limit: usize,
        /// Most bytes of rows as the protocol encodes them.
        bytes: usize,
    },
    /// [`Engine::timeline`].
    Timeline {
        /// Run (empty: a version 1 pane).
        run: String,
        /// Pane.
        pane: u64,
        /// Anchor.
        at: At,
        /// Rows before it.
        before: usize,
        /// Rows after it.
        after: usize,
    },
    /// [`Engine::details`].
    Details {
        /// Row id.
        row: String,
    },
    /// [`Engine::output`].
    Output {
        /// Row id.
        row: String,
        /// Where.
        from: u64,
        /// Most bytes.
        max: usize,
    },
    /// [`Engine::panes`].
    Panes {
        /// From (ms).
        from: Option<u64>,
        /// To (ms).
        to: Option<u64>,
    },
    /// [`Engine::verify`].
    Verify,
    /// [`Engine::records`].
    Records {
        /// The list's filter.
        filter: crate::service::Filter,
        /// Where to go on.
        cursor: Option<String>,
        /// Most rows.
        limit: usize,
        /// Most bytes of rows as the protocol encodes them.
        bytes: usize,
        /// The serving instance's running run; now.
        ctx: crate::records::ListCtx,
    },
    /// [`Engine::export`].
    Export {
        /// The serving instance's chain.
        chain: String,
        /// Where to go on.
        cursor: Option<String>,
        /// Most bytes.
        max: usize,
    },
}

/// An answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// To a search.
    Hits(Hits),
    /// To a timeline.
    Timeline(Timeline),
    /// To details.
    Details(Box<Details>),
    /// To output.
    Output(OutPage),
    /// To panes.
    Panes(Vec<PaneSummary>),
    /// To verify.
    Verify(VerifySummary),
    /// To records.
    Records(crate::records::RecordsPage),
    /// To an export page.
    Export(crate::export::ExportPart),
    /// No answer.
    Failed(QueryError),
}

#[derive(Default)]
struct State {
    queue: VecDeque<(Ticket, Ask)>,
    done: Vec<(Ticket, Answer)>,
    running: Option<Ticket>,
    nudged: bool,
    stop: bool,
}

struct Inner {
    state: Mutex<State>,
    cv: Condvar,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The reader thread and its queue.
pub struct Reader {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Reader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reader").finish_non_exhaustive()
    }
}

/// Answers one ask on this thread (the reader thread, and the fuzz target).
pub(crate) fn run(e: &mut Engine, a: Ask) -> Answer {
    let r = match a {
        Ask::Search {
            filter,
            cursor,
            limit,
            bytes,
        } => e
            .search_for(
                &filter,
                cursor.as_deref(),
                limit,
                bytes,
                crate::query::SLICE,
            )
            .map(Answer::Hits),
        Ask::Timeline {
            run,
            pane,
            at,
            before,
            after,
        } => e
            .timeline(&run, pane, &at, before, after)
            .map(Answer::Timeline),
        Ask::Details { row } => e.details(&row).map(|d| Answer::Details(Box::new(d))),
        Ask::Output { row, from, max } => e.output(&row, from, max).map(Answer::Output),
        Ask::Panes { from, to } => e.panes(from, to).map(Answer::Panes),
        Ask::Verify => e.verify().map(Answer::Verify),
        Ask::Records {
            filter,
            cursor,
            limit,
            bytes,
            ctx,
        } => e
            .records(&filter, cursor.as_deref(), limit, bytes, &ctx)
            .map(Answer::Records),
        Ask::Export { chain, cursor, max } => {
            e.export(&chain, cursor.as_deref(), max).map(Answer::Export)
        }
    };
    r.unwrap_or_else(Answer::Failed)
}

impl Reader {
    /// Starts the thread over the data folder `data` (the instance that
    /// holds the data folder's lock: it keeps the index files).
    pub fn spawn(data: PathBuf, out: Arc<dyn OutputSource>) -> std::io::Result<Self> {
        Self::start(data, out, false)
    }

    /// Starts the thread over the data folder `data` for a reader in
    /// another process ([`Engine::read_only`]): it writes nothing there.
    pub fn spawn_read_only(data: PathBuf, out: Arc<dyn OutputSource>) -> std::io::Result<Self> {
        Self::start(data, out, true)
    }

    fn start(data: PathBuf, out: Arc<dyn OutputSource>, read_only: bool) -> std::io::Result<Self> {
        let inner = Arc::new(Inner {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
        });
        let i2 = Arc::clone(&inner);
        let thread = std::thread::Builder::new()
            .name("audit-reader".into())
            .spawn(move || {
                let mut engine = if read_only {
                    Engine::read_only(data, out)
                } else {
                    Engine::new(data, out)
                };
                loop {
                    let job = {
                        let mut st = lock(&i2.state);
                        loop {
                            if st.stop {
                                return;
                            }
                            if let Some(j) = st.queue.pop_front() {
                                st.running = Some(j.0);
                                break Some(j);
                            }
                            if st.nudged {
                                st.nudged = false;
                                break None;
                            }
                            st = i2.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    match job {
                        Some((t, a)) => {
                            let ans = run(&mut engine, a);
                            let mut st = lock(&i2.state);
                            st.running = None;
                            st.done.push((t, ans));
                            i2.cv.notify_all();
                        }
                        // The log grew: keep the index up to date while
                        // idle. A failure is met again at the next ask.
                        None => {
                            let _ = engine.refresh();
                        }
                    }
                }
            })?;
        Ok(Self {
            inner,
            thread: Some(thread),
        })
    }

    /// Queues an ask.
    pub fn ask(&self, t: Ticket, a: Ask) {
        let mut st = lock(&self.inner.state);
        if st.queue.len() >= MAX_QUEUE {
            let oldest = st
                .queue
                .iter()
                .position(|(_, a)| matches!(a, Ask::Search { .. }));
            match oldest {
                Some(i) => {
                    if let Some((old, _)) = st.queue.remove(i) {
                        st.done.push((old, Answer::Failed(QueryError::Cancelled)));
                    }
                }
                None => {
                    st.done.push((t, Answer::Failed(QueryError::Busy)));
                    return;
                }
            }
        }
        st.queue.push_back((t, a));
        self.inner.cv.notify_all();
    }

    /// Drops a waiting ask (a running one finishes); whether it waited.
    pub fn cancel(&self, t: Ticket) -> bool {
        let mut st = lock(&self.inner.state);
        let before = st.queue.len();
        st.queue.retain(|(x, _)| *x != t);
        before != st.queue.len()
    }

    /// The log grew: the thread brings the index up to date when idle.
    pub fn nudge(&self) {
        let mut st = lock(&self.inner.state);
        st.nudged = true;
        self.inner.cv.notify_all();
    }

    /// Answers ready, oldest first (never blocks).
    pub fn take(&self) -> Vec<(Ticket, Answer)> {
        std::mem::take(&mut lock(&self.inner.state).done)
    }

    /// Asks waiting, running or answered and not taken.
    pub fn outstanding(&self) -> usize {
        let st = lock(&self.inner.state);
        st.queue.len() + usize::from(st.running.is_some()) + st.done.len()
    }

    /// Waits up to `timeout` for the answer of `t` (tests, and a caller
    /// that may wait); other answers stay for [`take`](Self::take).
    pub fn wait(&self, t: Ticket, timeout: Duration) -> Option<Answer> {
        let until = Instant::now() + timeout;
        let mut st = lock(&self.inner.state);
        loop {
            if let Some(i) = st.done.iter().position(|(x, _)| *x == t) {
                return Some(st.done.remove(i).1);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            st = self
                .inner
                .cv
                .wait_timeout(st, left)
                .map_or_else(|e| e.into_inner().0, |(g, _)| g);
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        lock(&self.inner.state).stop = true;
        self.inner.cv.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
