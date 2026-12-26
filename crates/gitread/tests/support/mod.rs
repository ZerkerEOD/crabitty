//! Folders made for one test, and git as the tests themselves call it to
//! build repositories (the crate under test only reads them).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use crabitty_gitread::find::Repo;
use crabitty_gitread::run::{Cancel, Finder, Git, Runner};

/// A folder of its own, removed at the end of the test.
pub struct Temp(PathBuf);

impl Temp {
    pub fn new() -> Self {
        Self::below(&std::env::temp_dir()).unwrap()
    }

    /// One below `base`, which may refuse it.
    pub fn below(base: &Path) -> std::io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("gitread-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        // The real path: `enclosing` answers with real paths, and the
        // temporary folder is behind a link on macOS.
        let real = std::fs::canonicalize(&dir).unwrap();
        let text = real.to_str().unwrap();
        Ok(Self(PathBuf::from(
            text.strip_prefix(r"\\?\").unwrap_or(text),
        )))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Writes a file below the folder, with the folders it needs.
    pub fn write(&self, name: &str, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    pub fn folder(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    /// A git folder made by hand at `name`: enough for git to take it for
    /// one.
    pub fn git_folder(&self, name: &str, config: &str) -> PathBuf {
        self.folder(&format!("{name}/objects"));
        self.folder(&format!("{name}/refs/heads"));
        self.write(&format!("{name}/HEAD"), "ref: refs/heads/main\n");
        self.write(&format!("{name}/config"), config);
        self.0.join(name)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A `Repo` over a hand-made git folder.
pub fn repo(root: &Path) -> Repo {
    crabitty_gitread::find::at(root).expect("a repository")
}

/// The system's git, or `None` with a printed sentence.
pub fn git() -> Option<Git> {
    let first = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let found = Finder { first, fixed: None }.find();
    if found.is_none() {
        println!("SKIPPED: no git on this computer, so no repository could be made");
    }
    found
}

/// A place with a home folder, an empty hooks folder and the crate's
/// runner.
pub struct Place {
    pub temp: Temp,
    pub runner: Runner,
}

impl Place {
    pub fn new() -> Option<Self> {
        Self::on(Temp::new())
    }

    /// The same in a folder of the caller's choosing.
    pub fn on(temp: Temp) -> Option<Self> {
        let git = git()?;
        let runner = Runner {
            git,
            empty_dir: temp.folder("empty"),
            home: temp.folder("home"),
            cancel: Cancel::never(),
        };
        Some(Self { temp, runner })
    }

    /// Runs git the way a person would, without any of the crate's
    /// safeguards; whether it ended well, and what it said.
    pub fn person(&self, folder: &Path, args: &[&str]) -> (bool, String) {
        let mut c = Command::new(&self.runner.git.program);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                c.env_remove(name);
            }
        }
        let out = c
            .current_dir(folder)
            .args(args)
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", &self.runner.home)
            .env("USERPROFILE", &self.runner.home)
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "An Author")
            .env("GIT_AUTHOR_EMAIL", "author@example.com")
            .env("GIT_COMMITTER_NAME", "A Committer")
            .env("GIT_COMMITTER_EMAIL", "committer@example.com")
            .output()
            .expect("git starts");
        let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        (out.status.success(), said.into_owned())
    }

    /// As [`Self::person`], and it must end well.
    pub fn git(&self, folder: &Path, args: &[&str]) -> String {
        let (ok, said) = self.person(folder, args);
        assert!(ok, "git {args:?}: {said}");
        said
    }

    /// A repository on branch `main` without a commit.
    pub fn unborn(&self, name: &str) -> PathBuf {
        let root = self.temp.folder(name);
        self.git(&root, &["init", "--quiet"]);
        self.git(&root, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        root
    }

    /// A repository with one commit holding the file `one`.
    pub fn committed(&self, name: &str) -> PathBuf {
        let root = self.unborn(name);
        std::fs::write(root.join("one"), "first\n").unwrap();
        self.commit(&root, "The first commit");
        root
    }

    /// Commits everything in the work tree.
    pub fn commit(&self, root: &Path, message: &str) {
        self.git(root, &["add", "--all"]);
        self.git(root, &["commit", "--quiet", "--message", message]);
    }
}
