//! Deciding whether git may be run in a repository at all.
//!
//! Git reads the repository's own config whatever the caller does, and that
//! config can name programs git then starts. So before any git command the
//! repository's `config` (and a worktree's `config.worktree`) is read here
//! and every key is compared with a list of plain keys: what a clone and
//! ordinary use write, none of which starts a program in the commands of
//! [`crate::run`]. Any other key, known or not, makes the repository "not
//! plain". A list of plain keys is used, and not a list of bad ones,
//! because a later git may add a key that runs a program.
//!
//! A second, short list holds the keys that every command forces on its
//! command line (`FORCED` in `run.rs`): a hooks folder or a file-system
//! monitor of the repository is plain, since git never gets to use it.
//!
//! The reader of the file format is as strict as git's own: where git
//! would stop with an error, the file is not plain, so there is no text
//! that this module takes for harmless and git reads as something else.

use std::path::Path;

use crate::find::{Repo, Unread, read_small};
use crate::run::FORCED;

mod digest;

/// Largest config file read; a larger one is not plain.
pub const MAX_CONFIG: u64 = 256 << 10;
/// Most keys named in [`Judgement::NotPlain`].
pub const MAX_NAMED: usize = 8;
/// Longest name (characters) of a key in [`Judgement::NotPlain`]; a longer
/// one is cut.
pub const MAX_KEY: usize = 200;

/// The answer of [`judge`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Judgement {
    /// Every key is on the list: git may be run.
    Plain,
    /// At least one key is not (or the file cannot be read or parsed, or
    /// is too large). `keys` names up to [`MAX_NAMED`] of them in the
    /// form `section.subsection.name`, lower case section and name.
    NotPlain {
        /// The keys, or one entry describing why the file was not judged.
        keys: Vec<String>,
    },
}

/// Reads and judges the config of `repo` (shared `config`, and
/// `config.worktree` of this work tree when it exists).
pub fn judge(repo: &Repo) -> Judgement {
    judge_repo(repo, false)
}

/// As [`judge`], with the stricter rules for fetching ([`judge_text`]).
pub fn judge_for_fetch(repo: &Repo) -> Judgement {
    judge_repo(repo, true)
}

fn judge_repo(repo: &Repo, allow_fetch: bool) -> Judgement {
    let mut keys = Vec::new();
    for (path, optional) in files(repo) {
        let text = match read_small(&path, MAX_CONFIG) {
            Ok(text) => text,
            Err(Unread::Missing) if optional => continue,
            Err(why) => return not_judged(&path, why),
        };
        if let Judgement::NotPlain { keys: more } = judge_text(&text, allow_fetch) {
            keys.extend(more);
        }
    }
    verdict(keys)
}

/// The files judged, and whether each may be missing.
fn files(repo: &Repo) -> [(std::path::PathBuf, bool); 2] {
    [
        (repo.common_dir.join("config"), false),
        (repo.git_dir.join("config.worktree"), true),
    ]
}

fn not_judged(path: &Path, why: Unread) -> Judgement {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let why = match why {
        Unread::Missing => "is missing",
        Unread::Refused => "cannot be read",
        Unread::TooLarge => "is too large",
    };
    Judgement::NotPlain {
        keys: vec![format!("the file \"{name}\" {why}")],
    }
}

fn verdict(mut keys: Vec<String>) -> Judgement {
    if keys.is_empty() {
        return Judgement::Plain;
    }
    keys.truncate(MAX_NAMED);
    Judgement::NotPlain { keys }
}

/// Judges one config file's text. `allow_fetch` is false for reading; when
/// true the keys a fetch also depends on (addresses, refspecs) are held to
/// the stricter rule for fetching.
pub fn judge_text(text: &[u8], allow_fetch: bool) -> Judgement {
    if u64::try_from(text.len()).unwrap_or(u64::MAX) > MAX_CONFIG {
        return Judgement::NotPlain {
            keys: vec!["the file is too large".to_owned()],
        };
    }
    let entries = match parse(text) {
        Ok(entries) => entries,
        Err(line) => {
            return Judgement::NotPlain {
                keys: vec![format!("line {line} cannot be understood")],
            };
        }
    };
    let mut keys: Vec<String> = Vec::new();
    for e in &entries {
        if is_plain(e, allow_fetch) {
            continue;
        }
        let key: String = e.key().chars().take(MAX_KEY).collect();
        if !keys.contains(&key) {
            keys.push(key);
            if keys.len() == MAX_NAMED {
                break;
            }
        }
    }
    verdict(keys)
}

/// A stamp of the judged files (lengths and a hash of their bytes), kept
/// with a person's "trust this repository" so that a changed config asks
/// again.
///
/// The hash is SHA-256: whoever can write the config must not be able to
/// write another one with the stamp of the trusted one. `None` when a file
/// cannot be read or is too large: such a repository cannot be trusted.
pub fn stamp(repo: &Repo) -> Option<String> {
    let mut out = String::from("1");
    for (path, optional) in files(repo) {
        match read_small(&path, MAX_CONFIG) {
            Ok(text) => {
                out.push_str(&format!(":{}-{}", text.len(), digest::sha256_hex(&text)));
            }
            Err(Unread::Missing) if optional => out.push_str(":none"),
            Err(_) => return None,
        }
    }
    Some(out)
}

/// The address of the remote called `name` (`remote.<name>.url`), as
/// written; the first when there are several (the one git fetches from).
/// Reads the shared config only; runs nothing.
pub fn remote_url(repo: &Repo, name: &str) -> Option<String> {
    let entries = shared(repo)?;
    let mut urls: Vec<&str> = Vec::new();
    for e in entries.iter().filter(|e| e.is("remote", Some(name), "url")) {
        match e.value.as_deref() {
            // An empty value forgets the ones before it.
            None | Some("") => urls.clear(),
            Some(url) => urls.push(url),
        }
    }
    urls.first().map(|u| (*u).to_owned())
}

/// The remote the branch follows (`branch.<name>.remote`), when set.
pub fn branch_remote(repo: &Repo, branch: &str) -> Option<String> {
    last(&shared(repo)?, "branch", Some(branch), "remote")
}

/// `user.email` of the repository's own config, when set there.
pub fn user_email(repo: &Repo) -> Option<String> {
    let own = read_small(&repo.git_dir.join("config.worktree"), MAX_CONFIG)
        .ok()
        .and_then(|text| parse(&text).ok())
        .and_then(|entries| last(&entries, "user", None, "email"));
    own.or_else(|| last(&shared(repo)?, "user", None, "email"))
}

fn shared(repo: &Repo) -> Option<Vec<Entry>> {
    parse(&read_small(&repo.common_dir.join("config"), MAX_CONFIG).ok()?).ok()
}

/// The last value of a key, which is the one that counts.
fn last(entries: &[Entry], section: &str, sub: Option<&str>, name: &str) -> Option<String> {
    entries
        .iter()
        .rev()
        .find(|e| e.is(section, sub, name))
        .and_then(|e| e.value.clone())
        .filter(|v| !v.is_empty())
}

// ------------------------------------------------------- the plain keys

/// What may stand between a section's name and a key's name.
#[derive(Clone, Copy, Debug)]
enum Sub {
    /// Nothing.
    None,
    /// Anything (the name of a remote, a branch, a submodule).
    Any,
    /// Exactly this.
    Is(&'static str),
}

/// What a value must be for its key to be plain.
#[derive(Clone, Copy, Debug)]
enum Rule {
    /// Anything: the key starts no program whatever its value.
    Any,
    /// The address of a repository ([`plain_address`]).
    Address,
    /// The address of a submodule: judged by the rule for reading also
    /// before a fetch, which never contacts a submodule.
    SubmoduleAddress,
    /// A remote's refspec: anything for reading; for fetching it must
    /// write under `refs/remotes/` only.
    Refspec,
    /// Anything for reading; for fetching only "no": with it a fetch
    /// deletes the person's own tags.
    OffToFetch,
    /// Exactly one of these.
    OneOf(&'static [&'static str]),
}

/// Keys that are plain: section, what follows it, names, rule for the
/// value. Names are lower case, as the parser gives them.
///
/// **Adding one:** show from git's documentation that it starts no program
/// and brings in no other file in any command of [`crate::run`], and add
/// its test to `tests/plain_keys.rs` (a test there fails until you do).
const PLAIN: &[(&str, Sub, &[&str], Rule)] = &[
    // The format of the repository and of the file system it was made on,
    // sizes and switches of git's own code.
    (
        "core",
        Sub::None,
        &[
            "abbrev",
            "autocrlf",
            "bare",
            "bigfilethreshold",
            "checkstat",
            "commentchar",
            "commitgraph",
            "compression",
            "eol",
            "filemode",
            "fscache",
            "fsmonitorhookversion",
            "hidedotfiles",
            "ignorecase",
            "logallrefupdates",
            "longpaths",
            "loosecompression",
            "multipackindex",
            "precomposeunicode",
            "preloadindex",
            "protecthfs",
            "protectntfs",
            "quotepath",
            "repositoryformatversion",
            "safecrlf",
            "sharedrepository",
            "sparsecheckout",
            "sparsecheckoutcone",
            "splitindex",
            "symlinks",
            "trustctime",
            "untrackedcache",
            "whitespace",
        ],
        Rule::Any,
    ),
    // `config.worktree` is judged too, so the switch for it is harmless.
    (
        "extensions",
        Sub::None,
        &[
            "noop",
            "partialclone",
            "preciousobjects",
            "relativeworktrees",
            "worktreeconfig",
        ],
        Rule::Any,
    ),
    (
        "extensions",
        Sub::None,
        &["compatobjectformat", "objectformat"],
        Rule::OneOf(&["sha1", "sha256"]),
    ),
    // Only the two names: the value may also be an address of some store.
    (
        "extensions",
        Sub::None,
        &["refstorage"],
        Rule::OneOf(&["files", "reftable"]),
    ),
    // Remotes.
    ("remote", Sub::Any, &["url", "pushurl"], Rule::Address),
    ("remote", Sub::Any, &["fetch"], Rule::Refspec),
    ("remote", Sub::Any, &["prunetags"], Rule::OffToFetch),
    (
        "remote",
        Sub::Any,
        &[
            "followremotehead",
            // Written by GitHub's command line; git does not read it.
            "gh-resolved",
            "mirror",
            "partialclonefilter",
            "promisor",
            "prune",
            "push",
            "skipdefaultupdate",
            "skipfetchall",
            "tagopt",
        ],
        Rule::Any,
    ),
    ("remote", Sub::None, &["pushdefault"], Rule::Any),
    // Branches.
    (
        "branch",
        Sub::Any,
        &[
            "description",
            "merge",
            "pushremote",
            "rebase",
            // `crate::run` checks the one it gives to a fetch.
            "remote",
            // Written by GitHub's command line and by editors; git does
            // not read them.
            "gh-merge-base",
            "github-pr-owner-number",
            "vscode-merge-base",
        ],
        Rule::Any,
    ),
    (
        "branch",
        Sub::None,
        &["autosetupmerge", "autosetuprebase", "sort"],
        Rule::Any,
    ),
    // Who writes commits, and habits of committing. Signing happens when a
    // commit is made; the program that signs is `gpg.*`, which is not here.
    (
        "user",
        Sub::None,
        &["email", "name", "signingkey", "useconfigonly"],
        Rule::Any,
    ),
    ("author", Sub::None, &["email", "name"], Rule::Any),
    ("committer", Sub::None, &["email", "name"], Rule::Any),
    (
        "commit",
        Sub::None,
        &["cleanup", "gpgsign", "status", "verbose"],
        Rule::Any,
    ),
    ("tag", Sub::None, &["gpgsign", "sort"], Rule::Any),
    ("init", Sub::None, &["defaultbranch"], Rule::Any),
    (
        "i18n",
        Sub::None,
        &["commitencoding", "logoutputencoding"],
        Rule::Any,
    ),
    // Submodules: every run ignores them, and `submodule.recurse` is not
    // here. The word `update` may be a command line (`!…`), so only git's
    // own words pass.
    ("submodule", Sub::Any, &["url"], Rule::SubmoduleAddress),
    (
        "submodule",
        Sub::Any,
        &["active", "branch", "ignore", "shallow"],
        Rule::Any,
    ),
    (
        "submodule",
        Sub::Any,
        &["update"],
        Rule::OneOf(&["checkout", "merge", "none", "rebase"]),
    ),
    ("submodule", Sub::None, &["active"], Rule::Any),
    // Habits of pulling, pushing, merging, rebasing.
    ("pull", Sub::None, &["ff", "rebase"], Rule::Any),
    (
        "push",
        Sub::None,
        &[
            "autosetupremote",
            "default",
            "followtags",
            "useforceifincludes",
        ],
        Rule::Any,
    ),
    (
        "fetch",
        Sub::None,
        &["fsckobjects", "parallel", "prune"],
        Rule::Any,
    ),
    ("fetch", Sub::None, &["prunetags"], Rule::OffToFetch),
    (
        "merge",
        Sub::None,
        &[
            "conflictstyle",
            "ff",
            "log",
            "renamelimit",
            "renames",
            "stat",
        ],
        Rule::Any,
    ),
    (
        "rebase",
        Sub::None,
        &["autosquash", "autostash", "updaterefs"],
        Rule::Any,
    ),
    ("rerere", Sub::None, &["autoupdate", "enabled"], Rule::Any),
    (
        "checkout",
        Sub::None,
        &["defaultremote", "guess"],
        Rule::Any,
    ),
    (
        "worktree",
        Sub::None,
        &["guessremote", "userelativepaths"],
        Rule::Any,
    ),
    // How differences, states and logs look. `diff.external` and every
    // `diff.<name>.…` are not here.
    (
        "diff",
        Sub::None,
        &[
            "algorithm",
            "colormoved",
            "context",
            "ignoresubmodules",
            "interhunkcontext",
            "mnemonicprefix",
            "noprefix",
            "renamelimit",
            "renames",
            "submodule",
            "wserrorhighlight",
        ],
        Rule::Any,
    ),
    (
        "status",
        Sub::None,
        &[
            "aheadbehind",
            "branch",
            "relativepaths",
            "renamelimit",
            "renames",
            "short",
            "showstash",
            "showuntrackedfiles",
        ],
        Rule::Any,
    ),
    (
        "log",
        Sub::None,
        &["abbrevcommit", "date", "decorate", "mailmap", "showroot"],
        Rule::Any,
    ),
    ("apply", Sub::None, &["whitespace"], Rule::Any),
    (
        "color",
        Sub::None,
        &["branch", "diff", "interactive", "status", "ui"],
        Rule::Any,
    ),
    (
        "color",
        Sub::Is("branch"),
        &["current", "local", "plain", "remote", "upstream"],
        Rule::Any,
    ),
    (
        "color",
        Sub::Is("diff"),
        &[
            "commit",
            "context",
            "frag",
            "func",
            "meta",
            "new",
            "old",
            "plain",
            "whitespace",
        ],
        Rule::Any,
    ),
    (
        "color",
        Sub::Is("status"),
        &[
            "added",
            "branch",
            "changed",
            "header",
            "nobranch",
            "unmerged",
            "untracked",
            "updated",
        ],
        Rule::Any,
    ),
    (
        "advice",
        Sub::None,
        &[
            "addignoredfile",
            "detachedhead",
            "diverging",
            "skippedcherrypicks",
            "statushints",
        ],
        Rule::Any,
    ),
    // Upkeep: no run starts it (a fetch says so on its command line).
    // `gc.recentobjectshook` is not here.
    (
        "gc",
        Sub::None,
        &[
            "auto",
            "autodetach",
            "pruneexpire",
            "reflogexpire",
            "reflogexpireunreachable",
        ],
        Rule::Any,
    ),
    ("maintenance", Sub::None, &["auto", "strategy"], Rule::Any),
    (
        "index",
        Sub::None,
        &["skiphash", "sparse", "threads", "version"],
        Rule::Any,
    ),
    ("feature", Sub::None, &["manyfiles"], Rule::Any),
    ("transfer", Sub::None, &["fsckobjects"], Rule::Any),
    (
        "receive",
        Sub::None,
        &[
            "denycurrentbranch",
            "denydeletes",
            "denynonfastforwards",
            "fsckobjects",
        ],
        Rule::Any,
    ),
    // Git LFS as its own `install --local` writes it, letter for letter;
    // the program is looked up in the folders of the run's own PATH.
    (
        "filter",
        Sub::Is("lfs"),
        &["clean"],
        Rule::OneOf(&["git-lfs clean -- %f"]),
    ),
    (
        "filter",
        Sub::Is("lfs"),
        &["smudge"],
        Rule::OneOf(&["git-lfs smudge -- %f"]),
    ),
    (
        "filter",
        Sub::Is("lfs"),
        &["process"],
        Rule::OneOf(&["git-lfs filter-process"]),
    ),
    (
        "filter",
        Sub::Is("lfs"),
        &["required"],
        Rule::OneOf(&["true"]),
    ),
    // Git LFS's own notes. Its other keys can name programs
    // (`lfs.extension.…`, `lfs.customtransfer.…`).
    ("lfs", Sub::None, &["repositoryformatversion"], Rule::Any),
    ("lfs", Sub::Any, &["access", "locksverify"], Rule::Any),
    // Written by the graphical tool that comes with git; git does not
    // read them.
    ("gui", Sub::None, &["geometry", "wmstate"], Rule::Any),
];

/// Both lists in the form `section.name` or `section.*.name`, for the test
/// that every key has a test.
#[doc(hidden)]
pub fn plain_keys() -> Vec<String> {
    PLAIN
        .iter()
        .flat_map(|(section, sub, names, _)| {
            names.iter().map(move |name| match sub {
                Sub::None => format!("{section}.{name}"),
                Sub::Any => format!("{section}.*.{name}"),
                Sub::Is(s) => format!("{section}.{s}.{name}"),
            })
        })
        .chain(FORCED.iter().map(|(key, _)| key.to_ascii_lowercase()))
        .collect()
}

/// Whether every command sets this key itself, so that the repository's
/// value has no effect whatever it is.
fn is_forced(e: &Entry) -> bool {
    let key = e.key();
    e.sub.is_none() && FORCED.iter().any(|(k, _)| k.eq_ignore_ascii_case(&key))
}

fn is_plain(e: &Entry, allow_fetch: bool) -> bool {
    is_forced(e)
        || PLAIN.iter().any(|(section, sub, names, rule)| {
            *section == e.section
                && match (sub, e.sub.as_deref()) {
                    (Sub::None, None) | (Sub::Any, Some(_)) => true,
                    (Sub::Is(want), Some(is)) => *want == is,
                    _ => false,
                }
                && names.contains(&e.name.as_str())
                && rule.allows(e.value.as_deref(), allow_fetch)
        })
}

impl Rule {
    /// `value` is `None` for a key without `=`, which git takes for "yes".
    fn allows(self, value: Option<&str>, allow_fetch: bool) -> bool {
        match self {
            Self::Any => true,
            Self::Address => value.is_some_and(|v| plain_address(v, allow_fetch)),
            Self::SubmoduleAddress => value.is_some_and(|v| plain_address(v, false)),
            Self::Refspec => {
                !allow_fetch
                    || value.is_some_and(|v| v.split_whitespace().eq([v]) && remote_only(v))
            }
            Self::OffToFetch => {
                !allow_fetch
                    || value.is_some_and(|v| {
                        ["false", "no", "off", "0", ""]
                            .iter()
                            .any(|no| v.eq_ignore_ascii_case(no))
                    })
            }
            Self::OneOf(words) => value.is_some_and(|v| words.contains(&v)),
        }
    }
}

/// Whether a refspec writes under `refs/remotes/` and nowhere else.
fn remote_only(spec: &str) -> bool {
    // `^…` only leaves refs out.
    if spec.starts_with('^') {
        return !spec.contains(':');
    }
    spec.split_once(':').is_some_and(|(_, to)| {
        to.strip_prefix("refs/remotes/")
            .is_some_and(|rest| !rest.is_empty() && !rest.contains("..") && !rest.contains(':'))
    })
}

/// Whether `name` can be given to git as the name of a remote.
pub(crate) fn is_remote_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        // An option, this repository itself, or a folder above.
        && !name.starts_with('-')
        && !name.starts_with('.')
}

/// Whether an address is one git reaches without a program the address
/// names: `https://`, `ssh://`, `host:path` (with or without `user@`) or a
/// path. `http://`, `git://` and `file://` only for reading, where nothing
/// is contacted: a fetch uses https and ssh alone.
fn plain_address(address: &str, allow_fetch: bool) -> bool {
    // `name::address` runs a program called `git-remote-name`.
    if address.is_empty()
        || address.starts_with('-')
        || address.contains("::")
        || address.chars().any(char::is_control)
    {
        return false;
    }
    if let Some((scheme, rest)) = address.split_once("://") {
        // A host that starts with `-` would be an option of ssh.
        let host = rest.split('/').next().unwrap_or_default();
        let named = host.rsplit('@').next().unwrap_or_default();
        let sound = !host.starts_with('-') && !named.starts_with('-') && !named.is_empty();
        return match scheme {
            "https" | "ssh" => sound,
            "http" | "git" => sound && !allow_fetch,
            "file" => !allow_fetch,
            // Text with a `/` before `://` is a path.
            _ => scheme.contains('/'),
        };
    }
    match address.split_once(':') {
        Some((before, _)) if !before.contains('/') => {
            let host = before.rsplit('@').next().unwrap_or_default();
            !host.is_empty() && !host.starts_with('-') && host != "ext"
        }
        _ => true,
    }
}

// ------------------------------------------------------ the file format

/// One key with its value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    /// Lower case.
    pub section: String,
    /// As written (lower case for the old form `[section.sub]`).
    pub sub: Option<String>,
    /// Lower case.
    pub name: String,
    /// `None` for a key without `=`.
    pub value: Option<String>,
}

impl Entry {
    fn is(&self, section: &str, sub: Option<&str>, name: &str) -> bool {
        self.section == section && self.sub.as_deref() == sub && self.name == name
    }

    fn key(&self) -> String {
        match &self.sub {
            Some(sub) => format!("{}.{sub}.{}", self.section, self.name),
            None => format!("{}.{}", self.section, self.name),
        }
    }
}

/// The bytes of a config file, a line break and its return read as one.
struct Bytes<'a> {
    text: &'a [u8],
    at: usize,
    line: usize,
}

impl Bytes<'_> {
    /// The next byte; `None` at the end.
    fn next(&mut self) -> Option<u8> {
        let mut b = *self.text.get(self.at)?;
        self.at += 1;
        if b == b'\r' && self.text.get(self.at) == Some(&b'\n') {
            self.at += 1;
            b = b'\n';
        }
        if b == b'\n' {
            self.line += 1;
        }
        Some(b)
    }
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

fn is_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-'
}

/// Reads a config file; the error is the number of the line that git would
/// refuse (or that holds a NUL, which its text cannot carry).
pub(crate) fn parse(text: &[u8]) -> Result<Vec<Entry>, usize> {
    let mut bytes = Bytes {
        text: text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text),
        at: 0,
        line: 1,
    };
    if let Some(nul) = text.iter().position(|b| *b == 0) {
        return Err(1 + text[..nul].iter().filter(|b| **b == b'\n').count());
    }
    let mut entries = Vec::new();
    // The bytes of `section` or `section.subsection`.
    let mut section: Vec<u8> = Vec::new();
    while let Some(b) = bytes.next() {
        let line = bytes.line;
        match b {
            b if is_space(b) => {}
            b'#' | b';' => while bytes.next().is_some_and(|b| b != b'\n') {},
            b'[' => section = read_section(&mut bytes).ok_or(line)?,
            b if b.is_ascii_alphabetic() && !section.is_empty() => {
                let (name, value) = read_key(&mut bytes, b).ok_or(line)?;
                let full = String::from_utf8_lossy(&section);
                let (section, sub) = match full.split_once('.') {
                    Some((section, sub)) => (section.to_owned(), Some(sub.to_owned())),
                    None => (full.into_owned(), None),
                };
                entries.push(Entry {
                    section,
                    sub,
                    name,
                    value,
                });
            }
            _ => return Err(line),
        }
    }
    Ok(entries)
}

/// The rest of a section's line up to `]`.
fn read_section(bytes: &mut Bytes<'_>) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        match bytes.next()? {
            b']' if !out.is_empty() => return Some(out),
            b if is_key_byte(b) || b == b'.' => out.push(b.to_ascii_lowercase()),
            b' ' | b'\t' | b'\r' if !out.is_empty() => break,
            _ => return None,
        }
    }
    // A subsection in quotes.
    loop {
        match bytes.next()? {
            b' ' | b'\t' | b'\r' => {}
            b'"' => break,
            _ => return None,
        }
    }
    out.push(b'.');
    loop {
        match bytes.next()? {
            b'\n' => return None,
            b'"' => break,
            b'\\' => match bytes.next()? {
                b'\n' => return None,
                b => out.push(b),
            },
            b => out.push(b),
        }
    }
    (bytes.next()? == b']').then_some(out)
}

/// A key's name, whose first byte is `first`, and its value.
fn read_key(bytes: &mut Bytes<'_>, first: u8) -> Option<(String, Option<String>)> {
    let mut name = String::from(char::from(first.to_ascii_lowercase()));
    let mut b = bytes.next();
    while let Some(k) = b.filter(|b| is_key_byte(*b)) {
        name.push(char::from(k.to_ascii_lowercase()));
        b = bytes.next();
    }
    while matches!(b, Some(b' ' | b'\t')) {
        b = bytes.next();
    }
    match b {
        None | Some(b'\n') => Some((name, None)),
        Some(b'=') => Some((name, Some(read_value(bytes)?))),
        Some(_) => None,
    }
}

/// A value up to the end of its line: quotes, escapes, continued lines,
/// a comment after it, and no space at either end outside quotes.
fn read_value(bytes: &mut Bytes<'_>) -> Option<String> {
    let mut out: Vec<u8> = Vec::new();
    // The length without the unquoted space at the end.
    let mut kept = 0;
    let mut quoted = false;
    loop {
        let b = match bytes.next() {
            None | Some(b'\n') if quoted => return None,
            None | Some(b'\n') => break,
            Some(b) => b,
        };
        match b {
            b if is_space(b) && !quoted => {
                if !out.is_empty() {
                    out.push(b);
                }
                continue;
            }
            b'#' | b';' if !quoted => {
                while bytes.next().is_some_and(|b| b != b'\n') {}
                break;
            }
            b'"' => quoted = !quoted,
            b'\\' => match bytes.next() {
                // The value goes on in the next line.
                None | Some(b'\n') => {}
                Some(b't') => out.push(b'\t'),
                Some(b'b') => out.push(8),
                Some(b'n') => out.push(b'\n'),
                Some(b @ (b'\\' | b'"')) => out.push(b),
                Some(_) => return None,
            },
            b => out.push(b),
        }
        kept = out.len();
    }
    out.truncate(kept);
    Some(String::from_utf8_lossy(&out).into_owned())
}
