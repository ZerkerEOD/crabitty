//! An in-memory host for tests and the fuzz body: files keyed by the
//! path strings the plugin uses (`~/.ssh/config`), the broker's grant
//! rule applied to every access (a path outside the grants is `denied`,
//! as the real broker answers), a scripted `process.run`, and every other
//! call recorded with a configurable answer. Not used by the service.

use std::collections::BTreeMap;

use crabitty_plugin_rpc::api::{Command, Output, WitError};
use crabitty_plugin_rpc::value::Value;

use crate::host::{Grants, HostApi, HostError, Stat};

/// A scripted program: gets the command, returns its output.
pub type Runner = Box<dyn FnMut(&Command) -> Result<Output, WitError>>;

/// The fake host.
pub struct FakeHost {
    /// Files.
    pub files: BTreeMap<String, Vec<u8>>,
    /// Modification times (ms) per file.
    pub mtimes: BTreeMap<String, u64>,
    /// Directories that can be listed.
    pub dirs: Vec<String>,
    /// Whether `list_dir` works (the real host has no listing yet).
    pub listing: bool,
    /// The grants applied.
    pub grants: Grants,
    /// Runs programs.
    pub runner: Runner,
    /// Every non-brokered call: name and encoded arguments.
    pub calls: Vec<(String, Vec<u8>)>,
    /// Every brokered access: (`read`/`stat`/`replace`/`list`/`run`, target).
    pub accesses: Vec<(String, String)>,
    /// Functions the fake answers as unknown (as today's host does).
    pub unknown: Vec<String>,
    /// Next prompt or pane id returned.
    pub next_id: u64,
    clock: u64,
}

impl std::fmt::Debug for FakeHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeHost")
            .field("files", &self.files.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl FakeHost {
    /// A host with these grants, no files, programs failing with
    /// `unsupported`.
    pub fn new(granted: &[&str]) -> Self {
        let g: Vec<String> = granted.iter().map(|s| (*s).to_owned()).collect();
        Self {
            files: BTreeMap::new(),
            mtimes: BTreeMap::new(),
            dirs: Vec::new(),
            listing: true,
            grants: Grants::parse(&g),
            runner: Box::new(|c| Err(WitError::Unsupported(format!("{} not scripted", c.program)))),
            calls: Vec::new(),
            accesses: Vec::new(),
            unknown: Vec::new(),
            next_id: 1,
            clock: 1_000,
        }
    }

    /// Adds a file (and its directory to the listable ones).
    pub fn file(&mut self, path: &str, bytes: &[u8]) -> &mut Self {
        // Keyed as the accessors look it up (normalised).
        let path = &Self::norm(path).unwrap_or_else(|_| path.to_owned());
        self.files.insert(path.to_owned(), bytes.to_vec());
        self.clock += 1;
        self.mtimes.insert(path.to_owned(), self.clock);
        if let Some((d, _)) = path.rsplit_once('/')
            && !self.dirs.iter().any(|x| x == d)
        {
            self.dirs.push(d.to_owned());
        }
        self
    }

    /// The names of the recorded calls.
    pub fn call_names(&self) -> Vec<String> {
        self.calls.iter().map(|(n, _)| n.clone()).collect()
    }

    /// The last call of `name`, decoded as `T`.
    pub fn last_call<T: Value>(&self, name: &str) -> Option<T> {
        self.calls
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .and_then(|(_, a)| T::from_bytes(a).ok())
    }

    fn norm(path: &str) -> Result<String, HostError> {
        crate::glob::normalise(path)
            .ok_or_else(|| HostError::Wit(WitError::Denied("fs.read".into())))
    }

    fn granted(globs: &[String], path: &str) -> bool {
        globs.iter().any(|g| {
            let g = crate::glob::normalise(g).unwrap_or_else(|| g.clone());
            crate::glob::grant_matches(&g, path)
        })
    }
}

fn not_found() -> HostError {
    HostError::Wit(WitError::Other("no such file or directory".into()))
}

impl HostApi for FakeHost {
    fn read(&mut self, path: &str, limit: usize) -> Result<Vec<u8>, HostError> {
        let p = Self::norm(path)?;
        self.accesses.push(("read".into(), p.clone()));
        if !Self::granted(&self.grants.read, &p) {
            return Err(HostError::Wit(WitError::Denied("fs.read".into())));
        }
        let b = self.files.get(&p).ok_or_else(not_found)?;
        if b.len() > limit {
            return Err(HostError::TooLarge);
        }
        Ok(b.clone())
    }

    fn stat(&mut self, path: &str) -> Result<Stat, HostError> {
        let p = Self::norm(path)?;
        self.accesses.push(("stat".into(), p.clone()));
        if !Self::granted(&self.grants.read, &p) {
            return Err(HostError::Wit(WitError::Denied("fs.read".into())));
        }
        if self.dirs.contains(&p) {
            return Ok(Stat {
                size: 0,
                modified_ms: 0,
                dir: true,
            });
        }
        let b = self.files.get(&p).ok_or_else(not_found)?;
        Ok(Stat {
            size: b.len() as u64,
            modified_ms: self.mtimes.get(&p).copied().unwrap_or(0),
            dir: false,
        })
    }

    fn replace(&mut self, path: &str, contents: &[u8]) -> Result<(), HostError> {
        let p = Self::norm(path)?;
        self.accesses.push(("replace".into(), p.clone()));
        if !Self::granted(&self.grants.write, &p) {
            return Err(HostError::Wit(WitError::Denied("fs.write".into())));
        }
        let parent = p.rsplit_once('/').map(|(d, _)| d.to_owned());
        if let Some(d) = parent
            && !self.dirs.contains(&d)
        {
            return Err(not_found());
        }
        self.file(&p, contents);
        Ok(())
    }

    fn list_dir(&mut self, path: &str) -> Result<Vec<String>, HostError> {
        let p = Self::norm(path)?;
        self.accesses.push(("list".into(), p.clone()));
        if !self.listing {
            return Err(HostError::Wit(WitError::Unsupported(
                "directory listing".into(),
            )));
        }
        if !self.grants.read.iter().any(|g| {
            g.rsplit_once('/')
                .is_some_and(|(d, _)| crate::glob::grant_matches(d, &p))
        }) {
            return Err(HostError::Wit(WitError::Denied("fs.read".into())));
        }
        let prefix = format!("{p}/");
        let mut names: Vec<String> = self
            .files
            .keys()
            .filter_map(|k| k.strip_prefix(&prefix))
            .filter(|rest| !rest.contains('/'))
            .map(str::to_owned)
            .collect();
        names.extend(
            self.dirs
                .iter()
                .filter_map(|d| d.strip_prefix(&prefix))
                .filter(|rest| !rest.contains('/'))
                .map(str::to_owned),
        );
        names.sort();
        names.dedup();
        Ok(names)
    }

    fn run(&mut self, cmd: &Command) -> Result<Output, HostError> {
        self.accesses.push(("run".into(), cmd.program.clone()));
        if !self.grants.may_spawn(&cmd.program) {
            return Err(HostError::Wit(WitError::Denied("process.spawn".into())));
        }
        (self.runner)(cmd).map_err(HostError::Wit)
    }

    fn call(&mut self, name: &str, args: Vec<u8>) -> Result<Vec<u8>, HostError> {
        self.calls.push((name.to_owned(), args));
        if self.unknown.iter().any(|u| u == name) {
            return Err(HostError::Failed(format!("unknown function {name}")));
        }
        Ok(match name {
            "ui.open-prompt" | "terminal.open" | "terminal3.open-ssh" | "ui.choose-file" => {
                let id = self.next_id;
                self.next_id += 1;
                Ok::<u64, WitError>(id).to_bytes()
            }
            "settings.get-all" => {
                Ok::<Vec<crabitty_plugin_rpc::api::KeyValue>, WitError>(Vec::new()).to_bytes()
            }
            _ => Ok::<(), WitError>(()).to_bytes(),
        })
    }
}
