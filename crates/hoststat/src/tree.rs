//! A started program together with everything it starts, so that all of it
//! can be ended at once.
//!
//! [`prepare`] a [`Command`], spawn it, take hold of the child with
//! [`Tree::hold`], and [`Tree::end`] it when its time is up:
//!
//! - **Linux, macOS:** the program leads a process group of its own; the
//!   group is killed. A process that leaves the group on purpose (`setsid`,
//!   `setpgid`) is out of reach.
//! - **Windows:** the program is created suspended and without a console
//!   window, put in a job object that allows no breakaway, and only then
//!   resumed, so nothing it starts is ever outside the job; the job is
//!   terminated.
//! - **Elsewhere** the program alone is ended.
//!
//! Dropping a [`Tree`] ends nothing: what a program left behind on purpose
//! lives on. On Windows alone, everything in the job also ends when the
//! process that holds the tree dies without dropping it.

use std::io;
use std::process::{Child, Command};

/// Sets how `command` is started. On Windows this replaces creation flags
/// set before; the child then does not run until [`Tree::hold`].
pub fn prepare(command: &mut Command) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(command, crate::sys::CREATION_FLAGS);
    #[cfg(not(any(unix, windows)))]
    let _ = command;
}

/// The program a [`prepare`]d command started, and its descendants.
#[derive(Debug)]
pub struct Tree {
    #[cfg(unix)]
    group: Option<rustix::process::Pid>,
    /// None when the system refused one: then only the program itself can
    /// be ended.
    #[cfg(windows)]
    job: Option<crate::sys::Job>,
}

impl Tree {
    /// Takes hold of `child`, just spawned from a [`prepare`]d command, and
    /// on Windows lets it run.
    ///
    /// # Errors
    /// Windows could not let the program run; it has been ended and
    /// waited for.
    pub fn hold(child: &mut Child) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let group = i32::try_from(child.id())
                .ok()
                .and_then(rustix::process::Pid::from_raw);
            Ok(Self { group })
        }
        #[cfg(windows)]
        {
            let job = crate::sys::Job::new().filter(|j| j.assign(child).is_ok());
            let tree = Self { job };
            if let Err(e) = crate::sys::resume(child.id()) {
                tree.end(child);
                let _ = child.wait();
                return Err(e);
            }
            Ok(tree)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = child;
            Ok(Self {})
        }
    }

    /// Ends the program and everything it started, without waiting for it:
    /// the caller still waits for `child`.
    ///
    /// Call it only while `child` (the one given to [`Self::hold`]) has not
    /// been waited for: until then its process id, and so its group's,
    /// cannot name anything else.
    pub fn end(&self, child: &mut Child) {
        #[cfg(unix)]
        if let Some(group) = self.group {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
        // The program itself, in case it left its group or has no job.
        let _ = child.kill();
    }
}

#[cfg(windows)]
impl Drop for Tree {
    fn drop(&mut self) {
        if let Some(job) = &self.job {
            job.let_go();
        }
    }
}

#[cfg(test)]
#[path = "tree_tests.rs"]
mod tests;
